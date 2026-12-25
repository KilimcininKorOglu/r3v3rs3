//! Service-level health, container status and architecture topology for Docker Compose applications.

use super::Route;
use super::settings::{failure_box, fetch_json};
use crate::API_ENDPOINT;
use crate::components::action_button::{ActionIconButton, ActionVariant};
use crate::components::button::{Button, ButtonKind, ButtonSize};
use crate::components::compose_topology::ComposeTopologyGraph;
use crate::components::data_list::{Column, ListContent, ListOptions, Row, list_view};
use crate::components::tabs::{TabItem, Tabs};
use gloo_net::http::Request;
use r3v3rs3_api::container::ContainerHealth;
use r3v3rs3_api::i18n::Locale;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{ComposeServiceStatus, ComposeTopology};
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;
use yew_router::prelude::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ComposeViewMode {
    Graph,
    Table,
}

#[derive(Properties, PartialEq)]
pub struct Props {
    pub id: ShortId,
    pub locale: Locale,
}

#[function_component(AppServices)]
pub fn app_services(props: &Props) -> Html {
    let locale = props.locale;
    let id = props.id;
    let state = ServicesState {
        services: use_state(|| None),
        topology: use_state(|| None),
        error: use_state(|| None),
    };
    let view_mode = use_state(|| ComposeViewMode::Graph);

    {
        let state = state.clone();
        use_effect_with(id, move |&id| {
            load_data(locale, id, state);
        });
    }

    let refresh = {
        let state = state.clone();
        Callback::from(move |_: MouseEvent| {
            load_data(locale, id, state.clone());
        })
    };
    let ServicesState {
        services,
        topology,
        error,
    } = state;

    let navigator = use_navigator();
    let open_log = Callback::from(move |_: MouseEvent| {
        if let Some(navigator) = &navigator {
            navigator.push(&Route::AppLog { id });
        }
    });

    if let Some(err) = error.as_deref() {
        return html! { <div class="mt-8">{ failure_box(err) }</div> };
    }
    let Some(list) = (*services).as_ref() else {
        return html! {};
    };

    if list.is_empty() && topology.is_none() {
        return html! {};
    }

    html! {
        <div class="mt-8 bg-white dark:bg-neutral-800 shadow-sm border border-neutral-300 dark:border-neutral-700 rounded-md p-4 sm:p-6">
            { render_header(locale, &view_mode, &refresh) }
            { render_body(locale, *view_mode, topology.as_ref(), list, &open_log) }
        </div>
    }
}

fn render_body(
    locale: Locale,
    view_mode: ComposeViewMode,
    topology: Option<&ComposeTopology>,
    list: &[ComposeServiceStatus],
    open_log: &Callback<MouseEvent>,
) -> Html {
    match (view_mode, topology) {
        (ComposeViewMode::Table, _) => services_table(locale, open_log, list),
        (ComposeViewMode::Graph, Some(topo)) => html! {
            <ComposeTopologyGraph topology={topo.clone()} {locale} />
        },
        (ComposeViewMode::Graph, None) => html! {
            <div class="py-8 text-center text-xs text-neutral-500 dark:text-neutral-400">
                {locale.t("compose.topology_empty")}
            </div>
        },
    }
}

fn render_header(
    locale: Locale,
    view_mode: &UseStateHandle<ComposeViewMode>,
    refresh: &Callback<MouseEvent>,
) -> Html {
    let current_mode = **view_mode;
    let set_graph = {
        let view_mode = view_mode.clone();
        Callback::from(move |_: MouseEvent| view_mode.set(ComposeViewMode::Graph))
    };
    let set_table = {
        let view_mode = view_mode.clone();
        Callback::from(move |_: MouseEvent| view_mode.set(ComposeViewMode::Table))
    };

    html! {
        <div class="flex flex-wrap items-center justify-between gap-3 mb-5 pb-3 border-b border-neutral-200 dark:border-neutral-700">
            <div>
                <h3 class="text-base font-semibold text-neutral-900 dark:text-neutral-100">
                    {locale.t("compose.topology_title")}
                </h3>
                <p class="text-xs text-neutral-500 dark:text-neutral-400 mt-0.5">
                    {locale.t("compose.topology_desc")}
                </p>
            </div>
            <div class="flex items-center gap-3">
                <Tabs tabs={vec![
                    TabItem::click(locale.t("compose.topology_tab_graph"), set_graph, current_mode == ComposeViewMode::Graph),
                    TabItem::click(locale.t("compose.topology_tab_table"), set_table, current_mode == ComposeViewMode::Table),
                ]} />
                <Button kind={ButtonKind::Secondary} size={ButtonSize::Sm} onclick={refresh.clone()}>
                    {locale.t("apps.log_refresh")}
                </Button>
            </div>
        </div>
    }
}

/// The loaded services and topology of an app, and the error of the last load.
#[derive(Clone)]
struct ServicesState {
    services: UseStateHandle<Option<Vec<ComposeServiceStatus>>>,
    topology: UseStateHandle<Option<ComposeTopology>>,
    error: UseStateHandle<Option<String>>,
}

fn load_data(locale: Locale, id: ShortId, state: ServicesState) {
    spawn_local(async move {
        let path = format!("{API_ENDPOINT}/apps/{id}/services");
        let topo_path = format!("{API_ENDPOINT}/apps/{id}/topology");
        let loaded = async {
            let list = fetch_json::<Vec<ComposeServiceStatus>>(locale, Request::get(&path)).await?;
            let topo = fetch_json::<ComposeTopology>(locale, Request::get(&topo_path)).await?;
            Ok::<_, String>((list, topo))
        };
        match loaded.await {
            Ok((list, topo)) => {
                state.services.set(Some(list));
                state.topology.set(Some(topo));
                state.error.set(None);
            }
            Err(err) => state.error.set(Some(err)),
        }
    });
}

const SERVICE_COLUMNS: [Column; 5] = [
    Column {
        label: "apps.service_name",
        class: "font-mono",
    },
    Column {
        label: "apps.service_container",
        class: "font-mono",
    },
    Column {
        label: "apps.service_state",
        class: "",
    },
    Column {
        label: "apps.service_health",
        class: "",
    },
    Column {
        label: "apps.service_exit",
        class: "",
    },
];

fn services_table(
    locale: Locale,
    open_log: &Callback<MouseEvent>,
    list: &[ComposeServiceStatus],
) -> Html {
    let rows = list
        .iter()
        .map(|s| service_row(locale, open_log, s))
        .collect::<Vec<_>>();
    let content = ListContent {
        loaded: true,
        empty: "compose.topology_empty",
        columns: &SERVICE_COLUMNS,
        rows: &rows,
    };
    let options = ListOptions {
        embedded: true,
        compact: true,
        ..Default::default()
    };
    html! {
        <div class="rounded-md border border-neutral-300 dark:border-neutral-700">
            { list_view(locale, content, None, &options) }
        </div>
    }
}

fn service_row(locale: Locale, open_log: &Callback<MouseEvent>, s: &ComposeServiceStatus) -> Row {
    let exit_text = match s.exit_code {
        Some(code) => locale.tf("apps.service_exit_code", &[("code", &code.to_string())]),
        None => "-".to_string(),
    };
    Row {
        key: s.service.clone(),
        cells: vec![
            html! { {&s.service} },
            html! { {&s.container} },
            state_badge(&s.state),
            health_badge(locale, s.health),
            html! { {exit_text} },
        ],
        actions: html! {
            <ActionIconButton
                variant={ActionVariant::Logs}
                title={locale.t("apps.tabs_logs").to_string()}
                onclick={open_log.clone()}
            />
        },
    }
}

pub fn state_badge(state: &str) -> Html {
    if state == "running" {
        html! {
            <span class="inline-flex items-center gap-1.5 text-green-600 dark:text-green-400 font-medium">
                <span class="w-1.5 h-1.5 rounded-full bg-green-500"></span>
                {state}
            </span>
        }
    } else {
        html! {
            <span class="inline-flex items-center gap-1.5 text-neutral-500 dark:text-neutral-400 font-medium">
                <span class="w-1.5 h-1.5 rounded-full bg-neutral-400"></span>
                {state}
            </span>
        }
    }
}

pub fn health_badge(locale: Locale, health: Option<ContainerHealth>) -> Html {
    match health {
        Some(ContainerHealth::Healthy) => html! {
            <span class="inline-flex items-center px-1.5 py-0.5 rounded text-[11px] font-medium bg-green-100 text-green-800 dark:bg-green-900/30 dark:text-green-300">
                {locale.t("apps.service_healthy")}
            </span>
        },
        Some(ContainerHealth::Starting) => html! {
            <span class="inline-flex items-center px-1.5 py-0.5 rounded text-[11px] font-medium bg-amber-100 text-amber-800 dark:bg-amber-900/30 dark:text-amber-300">
                {locale.t("apps.service_starting")}
            </span>
        },
        Some(ContainerHealth::Unhealthy) => html! {
            <span class="inline-flex items-center px-1.5 py-0.5 rounded text-[11px] font-medium bg-red-100 text-red-800 dark:bg-red-900/30 dark:text-red-300">
                {locale.t("apps.service_unhealthy")}
            </span>
        },
        None => html! {
            <span class="text-neutral-400 dark:text-neutral-500">
                {locale.t("apps.service_no_healthcheck")}
            </span>
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The class list of the outer element of a badge.
    fn badge_class(badge: &Html) -> String {
        let yew::virtual_dom::VNode::VTag(tag) = badge else {
            panic!("the badge is no element: {badge:?}");
        };
        tag.attributes
            .iter()
            .find(|(name, _)| *name == "class")
            .map(|(_, class)| class.to_string())
            .unwrap_or_default()
    }

    /// Green means that the service works, so no other state may look like `running`, and the
    /// badge names the state that Docker reports.
    #[test]
    fn only_a_running_service_has_a_green_badge() {
        assert!(badge_class(&state_badge("running")).contains("text-green-"));
        for state in ["exited", "restarting", "paused", "dead"] {
            let badge = state_badge(state);
            assert!(!badge_class(&badge).contains("green"), "{state}");
            assert!(format!("{badge:?}").contains(state), "{state}");
        }
    }
}
