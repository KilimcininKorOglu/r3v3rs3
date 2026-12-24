//! The dialog that restores an S3 backup, as a new database or into an existing one.

use super::accounts::{INPUT_CLASS, LABEL_CLASS};
use super::databases::{form_input, version_select};
use super::settings::{fetch_json, send_json};
use crate::API_ENDPOINT;
use crate::components::button::{Button, ButtonKind};
use crate::components::modal::Modal;
use crate::components::select_value::use_select_value;
use crate::components::tabs::{TabItem, Tabs};
use crate::dialog::{self, Icon};
use crate::i18n::use_locale;
use gloo_net::http::Request;
use r3v3rs3_api::i18n::Locale;
use r3v3rs3_api::id::ShortId;
use r3v3rs3_api::platform::{AppEntry, EngineInfo, RestoreFromS3Request};
use wasm_bindgen_futures::spawn_local;
use yew::prelude::*;

/// Where the backup goes, as the account entered it.
enum Target {
    New {
        name: String,
        engine: String,
        version: String,
    },
    Existing(Option<ShortId>),
}

/// The request of the dialog, or the locale key of the reason why it cannot be sent.
fn restore_request(key: String, target: Target) -> Result<RestoreFromS3Request, &'static str> {
    let mut request = RestoreFromS3Request {
        key,
        target_db_id: None,
        new_database_name: None,
        engine: None,
        version: None,
        host_port: None,
    };
    match target {
        Target::Existing(id) => {
            request.target_db_id = Some(id.ok_or("backups.select_database")?);
        }
        Target::New {
            name,
            engine,
            version,
        } => {
            if engine.is_empty() {
                return Err("databases.engine_required");
            }
            let name = name.trim().parse();
            request.new_database_name = Some(name.map_err(|_| "databases.name_invalid")?);
            request.engine = Some(engine);
            request.version = (!version.is_empty()).then_some(version);
        }
    }
    Ok(request)
}

#[derive(Properties, PartialEq)]
pub struct S3RestoreModalProps {
    /// The S3 object key of the backup.
    pub object: String,
    pub databases: Vec<AppEntry>,
    pub on_close: Callback<()>,
    /// Loads the lists of the page again after a restore.
    pub on_restored: Callback<()>,
}

#[function_component(S3RestoreModal)]
pub fn s3_restore_modal(props: &S3RestoreModalProps) -> Html {
    let locale = use_locale();
    let existing = use_state(|| false);
    let name = use_state(String::new);
    let engine = use_state(String::new);
    let version = use_state(String::new);
    let database = use_state(|| Option::<ShortId>::None);
    let engines = use_state(Vec::<EngineInfo>::new);
    let busy = use_state(|| false);
    {
        let engines = engines.clone();
        use_effect_with((), move |_| load_engines(locale, engines));
    }
    let versions = engines
        .iter()
        .find(|info| info.engine == *engine)
        .map(|info| info.versions.clone())
        .unwrap_or_default();
    // A replica takes its data from its primary.
    let targets: Vec<(String, String)> = props
        .databases
        .iter()
        .filter(|app| app.spec.replica_of.is_none())
        .map(|app| (app.id.to_string(), app.name.to_string()))
        .collect();
    let labels: Vec<(String, String)> = engines
        .iter()
        .map(|info| (info.engine.clone(), info.label.clone()))
        .collect();
    let database_value = database.map(|id| id.to_string()).unwrap_or_default();
    let engine_ref = use_select_value((*engine).clone(), labels.len());
    let version_ref = use_select_value((*version).clone(), versions.len());
    let database_ref = use_select_value(database_value.clone(), targets.len());

    let pick_engine = {
        let (engine, version) = (engine.clone(), version.clone());
        Callback::from(move |value: String| {
            engine.set(value);
            version.set(String::new());
        })
    };
    let pick_database = {
        let database = database.clone();
        Callback::from(move |value: String| database.set(value.parse().ok()))
    };
    let onsubmit = {
        let (existing, name, engine, version, database, busy) = (
            existing.clone(),
            name.clone(),
            engine.clone(),
            version.clone(),
            database.clone(),
            busy.clone(),
        );
        let (object, targets) = (props.object.clone(), targets.clone());
        let (on_close, on_restored) = (props.on_close.clone(), props.on_restored.clone());
        Callback::from(move |event: SubmitEvent| {
            event.prevent_default();
            let target = if *existing {
                Target::Existing(*database)
            } else {
                Target::New {
                    name: (*name).clone(),
                    engine: (*engine).clone(),
                    version: (*version).clone(),
                }
            };
            let request = restore_request(object.clone(), target);
            let (targets, busy) = (targets.clone(), busy.clone());
            let (on_close, on_restored) = (on_close.clone(), on_restored.clone());
            spawn_local(async move {
                if send_restore(locale, request, &targets, busy).await {
                    on_close.emit(());
                    on_restored.emit(());
                }
            });
        })
    };
    let cancel = props.on_close.reform(|_: MouseEvent| ());

    html! {
        <Modal title={locale.t("databases.s3_restore")} on_close={props.on_close.clone()}>
            <p class="font-mono text-xs break-all text-neutral-600 dark:text-neutral-400">{&props.object}</p>
            { target_tabs(locale, &existing) }
            <form {onsubmit} class="mt-4">
                if *existing {
                    { select_field(locale.t("backups.database"), locale.t("backups.select_database_placeholder"), &targets, database_value, (database_ref, pick_database)) }
                } else {
                    { form_input(locale.t("common.name").into(), "".into(), &name) }
                    { select_field(locale.t("databases.engine"), locale.t("databases.pick_engine"), &labels, (*engine).clone(), (engine_ref, pick_engine)) }
                    { version_select(locale, &version, &versions, version_ref) }
                }
                <div class="flex justify-end gap-2 mt-6">
                    <Button kind={ButtonKind::Secondary} onclick={cancel}>{locale.t("common.cancel")}</Button>
                    <Button kind={ButtonKind::Success} r#type="submit" disabled={*busy}>{locale.t("backups.restore")}</Button>
                </div>
            </form>
        </Modal>
    }
}

fn load_engines(locale: Locale, engines: UseStateHandle<Vec<EngineInfo>>) {
    spawn_local(async move {
        let request = Request::get(&format!("{API_ENDPOINT}/databases/engines"));
        match fetch_json(locale, request).await {
            Ok(list) => engines.set(list),
            Err(err) => dialog::message(locale, &err, Icon::Error).await,
        }
    });
}

fn target_tabs(locale: Locale, existing: &UseStateHandle<bool>) -> Html {
    let tabs: Vec<TabItem> = [
        (false, "databases.s3_restore_new"),
        (true, "databases.s3_restore_existing"),
    ]
    .into_iter()
    .map(|(value, label)| {
        let handle = existing.clone();
        let onclick = Callback::from(move |_: MouseEvent| handle.set(value));
        TabItem::click(locale.t(label), onclick, **existing == value)
    })
    .collect();
    html! { <Tabs {tabs} /> }
}

/// A select element over `options`, pairs of a value and its label.
fn select_field(
    label: &'static str,
    placeholder: &'static str,
    options: &[(String, String)],
    value: String,
    (node, picked): (NodeRef, Callback<String>),
) -> Html {
    let onchange = picked.reform(|event: Event| {
        let select: web_sys::HtmlSelectElement = event.target_unchecked_into();
        select.value()
    });
    html! {
        <label class="block">
            <span class={LABEL_CLASS}>{label}</span>
            <select ref={node} class={INPUT_CLASS} {onchange}>
                <option key="" value="" selected={value.is_empty()}>{placeholder}</option>
                { for options.iter().map(|(id, name)| html! {
                    <option key={id.clone()} value={id.clone()} selected={*id == value}>{name.clone()}</option>
                }) }
            </select>
        </label>
    }
}

/// Sends the restore and shows its result. An existing database loses its data, so its restore
/// asks first. Returns whether the server accepted the restore.
async fn send_restore(
    locale: Locale,
    request: Result<RestoreFromS3Request, &'static str>,
    targets: &[(String, String)],
    busy: UseStateHandle<bool>,
) -> bool {
    let request = match request {
        Ok(request) => request,
        Err(key) => {
            dialog::message(locale, locale.t(key), Icon::Error).await;
            return false;
        }
    };
    let mut done = "databases.s3_restore_started";
    if let Some(id) = request.target_db_id.map(|id| id.to_string()) {
        done = "databases.s3_restored";
        let name = targets.iter().find(|(value, _)| *value == id);
        let name = name.map_or(id.as_str(), |(_, name)| name.as_str());
        let values = [("key", request.key.as_str()), ("name", name)];
        let question = locale.tf("databases.s3_restore_question", &values);
        if !dialog::confirm(locale, &question).await {
            return false;
        }
    }
    busy.set(true);
    let builder = Request::post(&format!("{API_ENDPOINT}/databases/s3/restore"));
    let sent = send_json(locale, builder, &request).await;
    busy.set(false);
    match &sent {
        Ok(()) => dialog::message(locale, locale.t(done), Icon::Success).await,
        Err(err) => dialog::message(locale, err, Icon::Error).await,
    }
    sent.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "databases/bcd-fgh/shop/1a2b.dump.gz";

    fn new_target(name: &str, engine: &str, version: &str) -> Target {
        Target::New {
            name: name.to_string(),
            engine: engine.to_string(),
            version: version.to_string(),
        }
    }

    /// Source: the contract of `RestoreFromS3Request`. A new database needs a name and an
    /// engine, and an unset version leaves the choice to the server.
    #[test]
    fn a_new_database_is_sent_with_its_name_and_engine() {
        let request = restore_request(KEY.into(), new_target(" shop ", "postgres", "")).unwrap();
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::json!({ "key": KEY, "new_database_name": "shop", "engine": "postgres" })
        );
        let request = restore_request(KEY.into(), new_target("shop", "postgres", "17")).unwrap();
        assert_eq!(request.version.as_deref(), Some("17"));
    }

    /// Source: the contract of `RestoreFromS3Request`. `target_db_id` alone selects an existing
    /// database.
    #[test]
    fn an_existing_database_is_sent_with_its_id() {
        let id = ShortId::new();
        let request = restore_request(KEY.into(), Target::Existing(Some(id))).unwrap();
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::json!({ "key": KEY, "target_db_id": id })
        );
    }

    /// A restore without a clear target must not reach the server.
    #[test]
    fn a_restore_without_a_valid_target_is_not_sent() {
        for target in [
            Target::Existing(None),
            new_target("shop", "", ""),
            new_target("", "postgres", ""),
            new_target("Shop DB", "postgres", ""),
        ] {
            assert!(restore_request(KEY.into(), target).is_err());
        }
    }
}
