use super::Route;
use super::resource_page::{
    AddIcon, FormCard, FormState, Notice, add_button, close_callback, delete_on_click, failed_view,
    form_modal, load, open_on_click, reload_callback, row_actions, save_result, saved_view,
    submit_callback, text_input, then_close, use_form_modal,
};
use super::settings::{fetch_json, post_json, send_json};
use crate::API_ENDPOINT;
use crate::auth::use_ensure_auth;
use crate::components::action_button::{ActionIconButton, ActionVariant};
use crate::components::button::{Button, ButtonKind, ButtonSize};
use crate::components::data_list::{Column, Row, list_card};
#[cfg(target_arch = "wasm32")]
use crate::format::format_passkey_error;
use crate::i18n::use_locale;
use crate::store::{ProxyStore, SessionStore};
use gloo_net::http::Request;
use r3v3rs3_api::{
    auth::{
        AccountCreated, AccountInfo, AccountUpdate, ApiTokenCreated, ApiTokenInfo,
        CreateApiTokenRequest, MIN_PASSWORD_LENGTH, NewAccount, PasskeyInfo,
        PasskeyRegisterRequest, Reauthentication, Role, TokenScope,
    },
    error::Error,
    i18n::Locale,
    id::ShortId,
    proxy::ProxyEntry,
};
use std::collections::BTreeSet;
use wasm_bindgen_futures::spawn_local;
use web_sys::{HtmlInputElement, HtmlSelectElement};
use yew::prelude::*;
use yew_router::prelude::*;
use yewdux::prelude::*;

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen::prelude::wasm_bindgen(module = "/js/webauthn.js")]
extern "C" {
    #[wasm_bindgen(js_name = isWebAuthnSupported)]
    fn is_web_authn_supported() -> bool;
    #[wasm_bindgen(js_name = createPasskey)]
    fn create_passkey(
        challenge_b64: &str,
        rp_id: &str,
        rp_name: &str,
        user_id_str: &str,
        user_name: &str,
        user_display_name: &str,
    ) -> js_sys::Promise;
}

#[cfg(not(target_arch = "wasm32"))]
fn is_web_authn_supported() -> bool {
    false
}

pub(super) const INPUT_CLASS: &str = "bg-neutral-50 dark:text-neutral-200 dark:bg-neutral-800 dark:border-neutral-600 border border-neutral-300 text-neutral-900 text-sm rounded-lg focus:ring-blue-500 focus:border-blue-500 block w-full p-2.5 disabled:opacity-60";
pub(super) const LABEL_CLASS: &str =
    "block mt-4 mb-2 text-sm font-medium text-neutral-900 dark:text-neutral-200";
pub(super) const HINT_CLASS: &str = "mt-2 text-sm text-neutral-500 dark:text-neutral-400";
const CHECKBOX_CLASS: &str =
    "flex items-center mt-4 text-sm font-medium text-neutral-900 dark:text-neutral-200";

const PATH: &str = "/accounts";

const COLUMNS: [Column; 6] = [
    Column {
        label: "accounts.username",
        class: "whitespace-nowrap",
    },
    Column {
        label: "accounts.role",
        class: "whitespace-nowrap",
    },
    Column {
        label: "accounts.proxies",
        class: "",
    },
    Column {
        label: "accounts.totp",
        class: "w-0 whitespace-nowrap text-center",
    },
    Column {
        label: "accounts.passkeys",
        class: "w-0 whitespace-nowrap text-center",
    },
    Column {
        label: "accounts.tokens",
        class: "w-0 whitespace-nowrap text-center",
    },
];

/// Each role with its value in the admin API and the translation key of its name.
const ROLES: [(Role, &str, &str); 3] = [
    (Role::Admin, "admin", "accounts.role_admin"),
    (Role::Editor, "editor", "accounts.role_editor"),
    (Role::Viewer, "viewer", "accounts.role_viewer"),
];

type AccountList = UseStateHandle<Option<Vec<AccountInfo>>>;

/// A saved account. A new account with TOTP shows its secret once.
type AccountNotice = UseStateHandle<Option<Notice<Option<String>>>>;

#[derive(Clone, PartialEq, Default)]
struct Form {
    /// The username of the edited account. `None` adds an account.
    editing: Option<String>,
    username: String,
    /// The password of a new account, or a new password. Empty keeps the password.
    password: String,
    /// The current password and the TOTP code of the own account. They confirm a new password and
    /// a passkey change.
    current_password: String,
    totp_code: String,
    role: Role,
    /// Whether the account sees only the selected proxies.
    restrict: bool,
    proxies: BTreeSet<ShortId>,
    totp: bool,
    passkeys: Vec<PasskeyInfo>,
    tokens: Vec<ApiTokenInfo>,
}

impl Form {
    fn edit(info: &AccountInfo) -> Self {
        Self {
            editing: Some(info.username.clone()),
            username: info.username.clone(),
            role: info.role,
            restrict: info.proxies.is_some(),
            proxies: info.proxies.clone().unwrap_or_default(),
            totp: info.totp,
            passkeys: info.passkeys.clone(),
            tokens: info.tokens.clone(),
            ..Default::default()
        }
    }

    /// Whether the form sets a new password for the account that is signed in.
    fn changes_own_password(&self, own: &str) -> bool {
        self.editing.as_deref() == Some(own) && !self.password.is_empty()
    }
}

/// The request that the form sends.
enum Change {
    Add(NewAccount),
    Update {
        username: String,
        update: AccountUpdate,
    },
}

#[function_component(Accounts)]
pub fn accounts() -> Html {
    use_ensure_auth();
    let locale = use_locale();
    let (session, _) = use_store::<SessionStore>();
    let (proxies, proxies_dispatch) = use_store::<ProxyStore>();
    let accounts = use_state(|| Option::<Vec<AccountInfo>>::None);
    let (form, open) = use_form_modal::<Form>();
    let notice = use_state(|| Option::<Notice<Option<String>>>::None);
    let sign_out = use_sign_out();

    let accounts_cloned = accounts.clone();
    use_effect_with((), move |_| {
        load(locale, accounts_cloned, PATH);
        spawn_local(async move {
            let request = Request::get(&format!("{API_ENDPOINT}/proxies"));
            match fetch_json::<Vec<ProxyEntry>>(locale, request).await {
                Ok(entries) => proxies_dispatch.reduce(|state| {
                    ProxyStore {
                        entries,
                        loaded: true,
                        ..(*state).clone()
                    }
                    .into()
                }),
                Err(message) => {
                    crate::dialog::message(locale, &message, crate::dialog::Icon::Error).await
                }
            }
        });
    });

    use_passkey_sync(&form, &accounts);

    if session.info.is_some() && !session.is_admin() {
        return html! { <Redirect<Route> to={Route::Home} /> };
    }

    let own = session
        .info
        .as_ref()
        .map(|info| info.username.clone())
        .unwrap_or_default();
    let rows = accounts
        .as_deref()
        .unwrap_or_default()
        .iter()
        .map(|info| {
            account_row(
                locale,
                info,
                (&proxies.entries, &own),
                (&form, &open),
                &accounts,
            )
        })
        .collect::<Vec<_>>();
    html! {
        <>
            { saved_view(&notice, |secret: &Option<String>| saved_message(locale, secret)) }
            { list_card(locale, accounts.is_some(), "accounts.empty", &COLUMNS, &rows) }
            { add_button(locale, open_on_click(&form, &open, Form::default())) }
            if *open {
                { form_view(locale, (&form, &open), &notice, &proxies.entries, (&own, &sign_out), &accounts) }
            }
        </>
    }
}

/// Returns a callback that leaves for the sign-in page. A new password and a deleted passkey end
/// every session of the account, also the one of this page.
#[hook]
fn use_sign_out() -> Callback<()> {
    let navigator = use_navigator();
    Callback::from(move |()| {
        if let Some(navigator) = &navigator {
            navigator.push(&Route::Logout);
        }
    })
}

/// Copies the passkeys of the edited account into the form after the list reloads, so a passkey
/// that the form added or removed shows at once.
#[hook]
fn use_passkey_sync(form: &UseStateHandle<Form>, accounts: &AccountList) {
    use_effect_with(accounts.clone(), {
        let form = form.clone();
        move |accounts| {
            if let Some(editing) = &form.editing
                && let Some(list) = accounts.as_ref()
                && let Some(info) = list.iter().find(|acc| &acc.username == editing)
                && form.passkeys != info.passkeys
            {
                let mut updated = (*form).clone();
                updated.passkeys = info.passkeys.clone();
                form.set(updated);
            }
        }
    });
}

/// The message of a saved account, with the TOTP secret of a new account.
fn saved_message(locale: Locale, secret: &Option<String>) -> Html {
    html! {
        <>
            <p>{locale.t("accounts.saved")}</p>
            if let Some(secret) = secret {
                <p class="mt-2 break-all">{locale.tf("accounts.totp_secret", &[("secret", secret)])}</p>
            }
        </>
    }
}

fn submit(
    locale: Locale,
    (form, open): FormState<Form>,
    notice: &AccountNotice,
    (own, sign_out): (&str, &Callback<()>),
    accounts: &AccountList,
) -> Callback<SubmitEvent> {
    let saved = if form.changes_own_password(own) {
        sign_out.clone()
    } else {
        then_close(reload_callback(locale, accounts, PATH), open)
    };
    let done = save_result(form, notice, saved);
    let (form, own) = (form.clone(), own.to_string());
    submit_callback(
        move || parse_form(locale, &form, &own).ok(),
        move |change| save(locale, change),
        done,
    )
}

fn account_row(
    locale: Locale,
    info: &AccountInfo,
    (proxies, own): (&[ProxyEntry], &str),
    (form, open): FormState<Form>,
    accounts: &AccountList,
) -> Row {
    // An admin cannot delete its own account.
    let delete = (info.username != own).then(|| {
        let question = locale.tf("accounts.confirm_delete", &[("username", &info.username)]);
        let path = format!("{PATH}/{}", path_segment(&info.username));
        delete_on_click(
            locale,
            question,
            path,
            reload_callback(locale, accounts, PATH),
        )
    });
    let totp = if info.totp { "common.yes" } else { "common.no" };
    let passkeys_text = if info.passkeys.is_empty() {
        "-".to_string()
    } else {
        info.passkeys.len().to_string()
    };
    let tokens_text = if info.tokens.is_empty() {
        "-".to_string()
    } else {
        info.tokens.len().to_string()
    };
    Row {
        key: info.username.clone(),
        cells: vec![
            html! { <>{info.username.clone()}</> },
            html! { <>{locale.t(role_key(info.role))}</> },
            html! { <>{proxies_label(locale, info.proxies.as_ref(), proxies)}</> },
            html! { <>{locale.t(totp)}</> },
            html! { <>{passkeys_text}</> },
            html! { <>{tokens_text}</> },
        ],
        actions: row_actions(locale, open_on_click(form, open, Form::edit(info)), delete),
    }
}

fn account_fields(
    locale: Locale,
    form: &UseStateHandle<Form>,
    own_account: bool,
    proxies: &[ProxyEntry],
    accounts: &AccountList,
    sign_out: &Callback<()>,
) -> Html {
    let editing = form.editing.is_some();
    let password_label = if editing {
        "accounts.new_password"
    } else {
        "accounts.password"
    };
    html! {
        <>
            <label class={LABEL_CLASS}>{locale.t("accounts.username")}</label>
            <input type="text" autocapitalize="off" autocomplete="off" value={form.username.clone()} oninput={text_input(form, |f| &mut f.username)} disabled={editing} class={INPUT_CLASS} />
            <label class={LABEL_CLASS}>{locale.t(password_label)}</label>
            <input type="password" autocomplete="new-password" value={form.password.clone()} oninput={text_input(form, |f| &mut f.password)} class={INPUT_CLASS} />
            if editing {
                <p class={HINT_CLASS}>{locale.t("accounts.new_password_hint")}</p>
            }
            if own_account {
                { confirmation_fields(locale, form) }
            }
            <label class={LABEL_CLASS}>{locale.t("accounts.role")}</label>
            { role_select(locale, form, own_account) }
            <p class={HINT_CLASS}>{locale.t("accounts.role_hint")}</p>
            if !form.role.is_admin() {
                { proxy_scope(locale, form, proxies) }
            }
            if !editing {
                { checkbox(form, locale.t("accounts.totp_enable"), |f| &mut f.totp) }
            }
            if editing {
                { passkey_list_view(locale, form, own_account, accounts, sign_out) }
                { token_list_view(locale, form, own_account, accounts) }
            }
        </>
    }
}

/// The current password and the TOTP code, which confirm a new password and a passkey change.
fn confirmation_fields(locale: Locale, form: &UseStateHandle<Form>) -> Html {
    html! {
        <>
            <label class={LABEL_CLASS}>{locale.t("accounts.current_password")}</label>
            <input type="password" autocomplete="current-password" value={form.current_password.clone()} oninput={text_input(form, |f| &mut f.current_password)} class={INPUT_CLASS} />
            <p class={HINT_CLASS}>{locale.t("accounts.current_password_hint")}</p>
            if form.totp {
                <label class={LABEL_CLASS}>{locale.t("login.totp")}</label>
                <input type="text" inputmode="numeric" autocomplete="one-time-code" value={form.totp_code.clone()} oninput={text_input(form, |f| &mut f.totp_code)} class={INPUT_CLASS} />
                <p class={HINT_CLASS}>{locale.t("accounts.totp_code_hint")}</p>
            }
        </>
    }
}

fn form_view(
    locale: Locale,
    (form, open): FormState<Form>,
    notice: &AccountNotice,
    proxies: &[ProxyEntry],
    (own, sign_out): (&str, &Callback<()>),
    accounts: &AccountList,
) -> Html {
    let parsed = parse_form(locale, form, own);
    let editing = form.editing.clone();
    let title = match &editing {
        Some(username) => locale.tf("accounts.edit_title", &[("username", username)]),
        None => locale.t("accounts.add_title").to_string(),
    };
    let touched = editing.is_some() || !form.username.is_empty() || !form.password.is_empty();
    let own_account = editing.as_deref() == Some(own);
    let fields = account_fields(locale, form, own_account, proxies, accounts, sign_out);
    let card = FormCard {
        title,
        notice: failed_view(notice),
        fields,
        error: parsed.as_ref().err().filter(|_| touched).cloned(),
        cancel: None,
        save_label: "accounts.save",
        can_save: parsed.is_ok(),
    };
    let onsubmit = submit(locale, (form, open), notice, (own, sign_out), accounts);
    form_modal(locale, card, onsubmit, close_callback(form, open))
}

fn checkbox(
    form: &UseStateHandle<Form>,
    label: &'static str,
    select: fn(&mut Form) -> &mut bool,
) -> Html {
    let mut current = (**form).clone();
    let checked = *select(&mut current);
    let form = form.clone();
    let onchange = Callback::from(move |event: Event| {
        let input: HtmlInputElement = event.target_unchecked_into();
        let mut updated = (*form).clone();
        *select(&mut updated) = input.checked();
        form.set(updated);
    });
    checkbox_view(label.to_string(), checked, onchange)
}

fn checkbox_view(label: String, checked: bool, onchange: Callback<Event>) -> Html {
    html! {
        <label class={CHECKBOX_CLASS}>
            <input type="checkbox" {checked} {onchange} class="w-4 h-4 mr-2 rounded" />
            {label}
        </label>
    }
}

fn role_select(locale: Locale, form: &UseStateHandle<Form>, disabled: bool) -> Html {
    let current = form.role;
    let form = form.clone();
    let onchange = Callback::from(move |event: Event| {
        let select: HtmlSelectElement = event.target_unchecked_into();
        let mut updated = (*form).clone();
        updated.role = parse_role(&select.value());
        form.set(updated);
    });
    html! {
        <select {onchange} {disabled} class={INPUT_CLASS}>
            { for ROLES.iter().map(|(role, value, key)| html! {
                <option value={*value} selected={*role == current}>{locale.t(key)}</option>
            }) }
        </select>
    }
}

/// The option that limits the account to a proxy list, and the proxies of the list.
fn proxy_scope(locale: Locale, form: &UseStateHandle<Form>, proxies: &[ProxyEntry]) -> Html {
    html! {
        <>
            { checkbox(form, locale.t("accounts.restrict"), |f| &mut f.restrict) }
            <p class={HINT_CLASS}>{locale.t("accounts.restrict_hint")}</p>
            if form.restrict {
                <div class="mt-2 grid gap-x-4 sm:grid-cols-2">
                    { for proxies.iter().map(|entry| proxy_checkbox(form, entry)) }
                </div>
            }
        </>
    }
}

fn proxy_checkbox(form: &UseStateHandle<Form>, entry: &ProxyEntry) -> Html {
    let id = entry.id;
    let checked = form.proxies.contains(&id);
    let form = form.clone();
    let onchange = Callback::from(move |_: Event| {
        let mut updated = (*form).clone();
        if !updated.proxies.remove(&id) {
            updated.proxies.insert(id);
        }
        form.set(updated);
    });
    checkbox_view(proxy_name(entry), checked, onchange)
}

/// Checks the form. The error is a message in the selected language. `own` is the account that is
/// signed in.
fn parse_form(locale: Locale, form: &Form, own: &str) -> Result<Change, String> {
    let password = form.password.as_str();
    let too_short = || {
        locale.error_message(&Error::PasswordTooShort {
            min: MIN_PASSWORD_LENGTH,
        })
    };
    let short = password.chars().count() < MIN_PASSWORD_LENGTH;
    // An admin sees every proxy.
    let proxies = (!form.role.is_admin() && form.restrict).then(|| form.proxies.clone());
    match &form.editing {
        None if form.username.trim().is_empty() => {
            Err(locale.t("accounts.username_required").to_string())
        }
        None if short => Err(too_short()),
        None => Ok(Change::Add(NewAccount {
            username: form.username.trim().to_string(),
            password: password.to_string(),
            role: form.role,
            proxies,
            totp: form.totp,
        })),
        Some(_) if !password.is_empty() && short => Err(too_short()),
        Some(username) => {
            update_confirmation(locale, form, own).map(|confirmation| Change::Update {
                username: username.clone(),
                update: AccountUpdate {
                    role: form.role,
                    proxies,
                    password: Some(form.password.clone()).filter(|new| !new.is_empty()),
                    confirmation,
                },
            })
        }
    }
}

/// The confirmation of an update. Only a new password of the own account needs one.
fn update_confirmation(locale: Locale, form: &Form, own: &str) -> Result<Reauthentication, String> {
    if form.changes_own_password(own) {
        confirmation(locale, form)
    } else {
        Ok(Reauthentication::default())
    }
}

/// The current password and the TOTP code of the form. The error names the empty field.
fn confirmation(locale: Locale, form: &Form) -> Result<Reauthentication, String> {
    let code = form.totp_code.trim();
    if form.current_password.is_empty() {
        return Err(locale.t("accounts.current_password_required").to_string());
    }
    if form.totp && code.is_empty() {
        return Err(locale.t("login.totp_required").to_string());
    }
    Ok(Reauthentication {
        current_password: Some(form.current_password.clone()),
        totp_code: form.totp.then(|| code.to_string()),
    })
}

/// The entry of `ROLES` that matches. No match is the role with the fewest rights.
fn find_role(matches: impl Fn(&(Role, &str, &str)) -> bool) -> (Role, &'static str, &'static str) {
    ROLES.into_iter().find(matches).unwrap_or(ROLES[2])
}

fn role_key(role: Role) -> &'static str {
    find_role(|(item, _, _)| *item == role).2
}

fn parse_role(value: &str) -> Role {
    find_role(|(_, item, _)| *item == value).0
}

/// The names of the proxies that the account sees.
fn proxies_label(
    locale: Locale,
    selected: Option<&BTreeSet<ShortId>>,
    proxies: &[ProxyEntry],
) -> String {
    let Some(selected) = selected else {
        return locale.t("accounts.all_proxies").to_string();
    };
    if selected.is_empty() {
        return locale.t("accounts.no_proxies").to_string();
    }
    selected
        .iter()
        .map(|id| {
            proxies
                .iter()
                .find(|entry| entry.id == *id)
                .map_or_else(|| id.to_string(), proxy_name)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn proxy_name(entry: &ProxyEntry) -> String {
    if entry.proxy.name.is_empty() {
        entry.id.to_string()
    } else {
        entry.proxy.name.clone()
    }
}

/// Percent-encodes a value for a path segment.
fn path_segment(value: &str) -> String {
    value
        .bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || b"-._~@".contains(&byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            }
        })
        .collect()
}

/// Sends the change. A new account with TOTP returns its secret.
async fn save(locale: Locale, change: Change) -> Result<Option<String>, String> {
    match change {
        Change::Add(account) => {
            let request = Request::post(&format!("{API_ENDPOINT}{PATH}"));
            let created: AccountCreated = post_json(locale, request, &account).await?;
            Ok(created.totp_secret)
        }
        Change::Update { username, update } => {
            let url = format!("{API_ENDPOINT}{PATH}/{}", path_segment(&username));
            send_json(locale, Request::put(&url), &update)
                .await
                .map(|()| None)
        }
    }
}

fn passkey_list_view(
    locale: Locale,
    form: &UseStateHandle<Form>,
    own_account: bool,
    accounts: &AccountList,
    sign_out: &Callback<()>,
) -> Html {
    let form_for_add = form.clone();
    let accounts_for_add = accounts.clone();
    let on_add_passkey = Callback::from(move |_| {
        let form = form_for_add.clone();
        let accounts = accounts_for_add.clone();
        spawn_local(async move {
            add_passkey_flow(locale, form, accounts).await;
        });
    });

    html! {
        <div class="mt-4 pt-4 border-t border-neutral-200 dark:border-neutral-700">
            <div class="flex justify-between items-center mb-2">
                <label class="text-sm font-medium text-neutral-900 dark:text-neutral-200">{locale.t("accounts.passkeys")}</label>
                if own_account && is_web_authn_supported() {
                    <Button kind={ButtonKind::Primary} size={ButtonSize::Sm} onclick={on_add_passkey}>
                        <AddIcon />
                        {locale.t("accounts.add_passkey")}
                    </Button>
                }
            </div>
            if form.passkeys.is_empty() {
                <p class={HINT_CLASS}>{locale.t("accounts.no_passkeys")}</p>
            } else {
                <div class="space-y-2 mt-2">
                    { for form.passkeys.iter().map(|pk| passkey_item(locale, pk, form, own_account, sign_out)) }
                </div>
            }
        </div>
    }
}

fn passkey_item(
    locale: Locale,
    pk: &PasskeyInfo,
    form: &UseStateHandle<Form>,
    own_account: bool,
    sign_out: &Callback<()>,
) -> Html {
    let (id, form, sign_out) = (pk.id.clone(), form.clone(), sign_out.clone());
    let on_delete = Callback::from(move |_| {
        let (id, form, sign_out) = (id.clone(), form.clone(), sign_out.clone());
        spawn_local(async move {
            delete_passkey_action(locale, id, form, sign_out).await;
        });
    });

    html! {
        <div class="flex justify-between items-center p-2 rounded border border-neutral-200 dark:border-neutral-700 bg-white dark:bg-neutral-800">
            <div class="flex items-center gap-2">
                <svg class="w-4 h-4 text-neutral-500" fill="none" stroke="currentColor" viewBox="0 0 24 24"><path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M15 7a2 2 0 012 2m4 0a6 6 0 01-7.743 5.743L11 17H9v2H7v2H4a1 1 0 01-1-1v-2.586a1 1 0 01.293-.707l5.964-5.964A6 6 0 1121 9z"></path></svg>
                <span class="text-sm font-medium text-neutral-800 dark:text-neutral-200">{&pk.name}</span>
            </div>
            if own_account {
                <ActionIconButton
                    variant={ActionVariant::Delete}
                    title={locale.t("common.delete").to_string()}
                    onclick={on_delete}
                />
            }
        </div>
    }
}

fn token_list_view(
    locale: Locale,
    form: &UseStateHandle<Form>,
    own_account: bool,
    accounts: &AccountList,
) -> Html {
    let form_for_add = form.clone();
    let accounts_for_add = accounts.clone();
    let on_add_token = Callback::from(move |_| {
        let form = form_for_add.clone();
        let accounts = accounts_for_add.clone();
        spawn_local(async move {
            add_token_flow(locale, form, accounts).await;
        });
    });

    html! {
        <div class="mt-4 pt-4 border-t border-neutral-200 dark:border-neutral-700">
            <div class="flex justify-between items-center mb-2">
                <label class="text-sm font-medium text-neutral-900 dark:text-neutral-200">{locale.t("accounts.tokens")}</label>
                if own_account {
                    <Button kind={ButtonKind::Primary} size={ButtonSize::Sm} onclick={on_add_token}>
                        <AddIcon />
                        {locale.t("accounts.add_token")}
                    </Button>
                }
            </div>
            if form.tokens.is_empty() {
                <p class={HINT_CLASS}>{locale.t("accounts.no_tokens")}</p>
            } else {
                <div class="space-y-2 mt-2">
                    { for form.tokens.iter().map(|tok| token_item(locale, tok, own_account, accounts, form)) }
                </div>
            }
        </div>
    }
}

fn token_item(
    locale: Locale,
    tok: &ApiTokenInfo,
    own_account: bool,
    accounts: &AccountList,
    form: &UseStateHandle<Form>,
) -> Html {
    let id = tok.id.clone();
    let accounts = accounts.clone();
    let form = form.clone();
    let on_delete = Callback::from(move |_| {
        let id = id.clone();
        let accounts = accounts.clone();
        let form = form.clone();
        spawn_local(async move {
            delete_token_action(locale, id, accounts, form).await;
        });
    });

    let scope_label = match tok.scope {
        TokenScope::Read => locale.t("accounts.token_scope_read"),
        TokenScope::Edit => locale.t("accounts.token_scope_edit"),
    };

    html! {
        <div class="flex justify-between items-center p-2 rounded border border-neutral-200 dark:border-neutral-700 bg-white dark:bg-neutral-800">
            <div class="flex items-center gap-2">
                <svg class="w-4 h-4 text-neutral-500" fill="none" stroke="currentColor" viewBox="0 0 24 24"><path stroke-linecap="round" stroke-linejoin="round" stroke-width="2" d="M15 7a2 2 0 012 2m4 0a6 6 0 01-7.743 5.743L11 17H9v2H7v2H4a1 1 0 01-1-1v-2.586a1 1 0 01.293-.707l5.964-5.964A6 6 0 1121 9z"></path></svg>
                <span class="text-sm font-medium text-neutral-800 dark:text-neutral-200">{&tok.name}</span>
                <span class="text-xs px-2 py-0.5 rounded font-mono bg-neutral-100 text-neutral-600 dark:bg-neutral-700 dark:text-neutral-300">
                    {scope_label}
                </span>
            </div>
            if own_account {
                <ActionIconButton
                    variant={ActionVariant::Delete}
                    title={locale.t("common.delete").to_string()}
                    onclick={on_delete}
                />
            }
        </div>
    }
}

async fn fetch_challenge(locale: Locale) -> Result<r3v3rs3_api::auth::PasskeyChallenge, String> {
    let path = format!("{API_ENDPOINT}/auth/passkey/challenge");
    fetch_json(locale, Request::get(&path)).await
}

/// The message of a browser passkey error. An error without a message gets the translated one.
#[cfg(target_arch = "wasm32")]
fn js_error_message(locale: Locale, err: wasm_bindgen::JsValue) -> String {
    if let Some(s) = err.as_string() {
        return s;
    }
    if let Ok(msg) = js_sys::Reflect::get(&err, &wasm_bindgen::JsValue::from_str("message"))
        && let Some(s) = msg.as_string()
    {
        return s;
    }
    locale.t("accounts.passkey_failed").to_string()
}

async fn register_passkey_request(
    locale: Locale,
    req: &PasskeyRegisterRequest,
) -> Result<(), String> {
    let path = format!("{API_ENDPOINT}/auth/passkey/register");
    send_json(locale, Request::post(&path), req).await
}

/// The confirmation of a passkey change. An empty field shows its message and returns `None`.
async fn passkey_confirmation(locale: Locale, form: &Form) -> Option<Reauthentication> {
    match confirmation(locale, form) {
        Ok(confirmation) => Some(confirmation),
        Err(message) => {
            crate::dialog::message(locale, &message, crate::dialog::Icon::Error).await;
            None
        }
    }
}

/// Empties the TOTP code after a request that sent it, because the server takes a code only once.
fn clear_totp_code(form: &UseStateHandle<Form>) {
    let mut updated = (**form).clone();
    updated.totp_code.clear();
    form.set(updated);
}

async fn add_passkey_flow(locale: Locale, form: UseStateHandle<Form>, accounts: AccountList) {
    let Some(confirmation) = passkey_confirmation(locale, &form).await else {
        return;
    };
    let prompt_msg = locale.t("accounts.passkey_name_prompt");
    let Some(name) = crate::dialog::prompt(locale, prompt_msg, "MacBook Touch ID").await else {
        return;
    };
    let name = name.trim().to_string();
    if name.is_empty() {
        return;
    }

    let challenge = match fetch_challenge(locale).await {
        Ok(c) => c,
        Err(e) => {
            crate::dialog::message(locale, &e, crate::dialog::Icon::Error).await;
            return;
        }
    };

    let username = form.username.clone();
    #[cfg(target_arch = "wasm32")]
    let reg_result = {
        let promise = create_passkey(
            &challenge.challenge,
            &challenge.rp_id,
            "r3v3rs3",
            &username,
            &username,
            &username,
        );
        match wasm_bindgen_futures::JsFuture::from(promise).await {
            Ok(js_val) => {
                let s = js_val.as_string().unwrap_or_default();
                serde_json::from_str::<serde_json::Value>(&s).ok()
            }
            Err(err) => {
                let raw_msg = js_error_message(locale, err);
                let msg = format_passkey_error(locale, &raw_msg);
                crate::dialog::message(locale, &msg, crate::dialog::Icon::Error).await;
                return;
            }
        }
    };
    #[cfg(not(target_arch = "wasm32"))]
    let reg_result: Option<serde_json::Value> = {
        let _ = (&challenge, &username);
        None
    };

    let Some(val) = reg_result else {
        return;
    };
    let req = PasskeyRegisterRequest {
        name,
        credential_id: val["credential_id"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
        public_key: val["public_key"].as_str().unwrap_or_default().to_string(),
        client_data_json: val["client_data_json"].as_str().map(str::to_string),
        confirmation,
    };

    let registered = register_passkey_request(locale, &req).await;
    clear_totp_code(&form);
    match registered {
        Ok(()) => load(locale, accounts, PATH),
        Err(msg) => crate::dialog::message(locale, &msg, crate::dialog::Icon::Error).await,
    }
}

/// The browser gives a passkey a base64 id, which can hold `/`, `+` and `=`.
fn passkey_deletion_url(id: &str) -> String {
    format!("{API_ENDPOINT}/auth/passkey/{}/delete", path_segment(id))
}

async fn delete_passkey_action(
    locale: Locale,
    id: String,
    form: UseStateHandle<Form>,
    sign_out: Callback<()>,
) {
    let Some(confirmation) = passkey_confirmation(locale, &form).await else {
        return;
    };
    if !crate::dialog::confirm(locale, locale.t("accounts.delete_passkey_confirm")).await {
        return;
    }
    let url = passkey_deletion_url(&id);
    match send_json(locale, Request::post(&url), &confirmation).await {
        Ok(()) => sign_out.emit(()),
        Err(msg) => {
            clear_totp_code(&form);
            crate::dialog::message(locale, &msg, crate::dialog::Icon::Error).await;
        }
    }
}

async fn add_token_flow(locale: Locale, form: UseStateHandle<Form>, accounts: AccountList) {
    let Some(name) =
        crate::dialog::prompt(locale, locale.t("accounts.token_name_prompt"), "my-token").await
    else {
        return;
    };
    let name = name.trim().to_string();
    if name.is_empty() {
        return;
    }
    let is_edit = form.role != Role::Viewer
        && crate::dialog::confirm(locale, locale.t("accounts.token_scope_prompt")).await;
    let scope = if is_edit {
        TokenScope::Edit
    } else {
        TokenScope::Read
    };

    let req = CreateApiTokenRequest { name, scope };
    let url = format!("{API_ENDPOINT}/auth/tokens");
    let created: ApiTokenCreated = match post_json(locale, Request::post(&url), &req).await {
        Ok(created) => created,
        Err(msg) => {
            crate::dialog::message(locale, &msg, crate::dialog::Icon::Error).await;
            return;
        }
    };
    let msg = format!(
        "{}\n\n{}",
        locale.t("accounts.token_created_warning"),
        created.token
    );
    crate::dialog::message(locale, &msg, crate::dialog::Icon::Success).await;
    let mut updated = (*form).clone();
    updated.tokens.push(ApiTokenInfo {
        id: created.id,
        name: created.name,
        scope: created.scope,
        created_at: created.created_at,
    });
    form.set(updated);
    load(locale, accounts, PATH);
}

async fn delete_token_action(
    locale: Locale,
    id: String,
    accounts: AccountList,
    form: UseStateHandle<Form>,
) {
    if !crate::dialog::confirm(locale, locale.t("accounts.delete_token_confirm")).await {
        return;
    }
    match super::resource_page::delete(locale, &format!("/auth/tokens/{id}")).await {
        Ok(()) => {
            let mut updated = (*form).clone();
            updated.tokens.retain(|t| t.id != id);
            form.set(updated);
            load(locale, accounts, PATH);
        }
        Err(msg) => crate::dialog::message(locale, &msg, crate::dialog::Icon::Error).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use r3v3rs3_api::proxy::Proxy;
    use serde_json::{json, to_value};

    fn web() -> ShortId {
        "web".parse().unwrap()
    }

    #[test]
    fn a_new_account_needs_a_username_and_a_long_password() {
        let form = Form {
            username: " editor ".into(),
            password: "editor-secret".into(),
            role: Role::Editor,
            restrict: true,
            proxies: BTreeSet::from([web()]),
            totp: true,
            ..Default::default()
        };
        let Ok(Change::Add(account)) = parse_form(Locale::En, &form, "root") else {
            panic!("the form is not valid");
        };
        assert_eq!(
            to_value(&account).unwrap(),
            json!({"username": "editor", "password": "editor-secret", "role": "editor", "proxies": ["web"], "totp": true})
        );

        let without_name = Form {
            username: " ".into(),
            ..form.clone()
        };
        assert_eq!(
            parse_form(Locale::En, &without_name, "root")
                .err()
                .as_deref(),
            Some(Locale::En.t("accounts.username_required"))
        );
        let short = Form {
            password: "short".into(),
            ..form
        };
        assert_eq!(
            parse_form(Locale::En, &short, "root").err(),
            Some(Locale::En.error_message(&Error::PasswordTooShort {
                min: MIN_PASSWORD_LENGTH
            }))
        );
    }

    #[test]
    fn an_update_keeps_an_empty_password_and_an_admin_gets_no_proxy_list() {
        let info = AccountInfo {
            username: "admin".into(),
            role: Role::Admin,
            proxies: None,
            totp: false,
            passkeys: Vec::new(),
            tokens: Vec::new(),
        };
        let form = Form {
            restrict: true,
            proxies: BTreeSet::from([web()]),
            ..Form::edit(&info)
        };
        let Ok(Change::Update { username, update }) = parse_form(Locale::En, &form, "root") else {
            panic!("the form is not valid");
        };
        assert_eq!(username, "admin");
        assert_eq!(to_value(&update).unwrap(), json!({"role": "admin"}));

        let viewer = Form {
            role: Role::Viewer,
            password: "new-password".into(),
            ..form
        };
        let Ok(Change::Update { update, .. }) = parse_form(Locale::En, &viewer, "root") else {
            panic!("the form is not valid");
        };
        assert_eq!(
            to_value(&update).unwrap(),
            json!({"role": "viewer", "proxies": ["web"], "password": "new-password"})
        );
    }

    /// Source: OWASP ASVS 5.0 7.5.1 (a full re-authentication before a change of the
    /// authentication factors). The server refuses a new own password without these values, so the
    /// form asks for them before it sends the change.
    #[test]
    fn a_new_own_password_needs_the_current_one_and_the_totp_code() {
        let form = Form {
            editing: Some("admin".into()),
            username: "admin".into(),
            password: "new-password".into(),
            role: Role::Admin,
            totp: true,
            ..Default::default()
        };
        let error = |form: &Form| parse_form(Locale::En, form, "admin").err();
        assert_eq!(
            error(&form).as_deref(),
            Some(Locale::En.t("accounts.current_password_required"))
        );
        let without_code = Form {
            current_password: "old-password".into(),
            totp_code: " ".into(),
            ..form
        };
        assert_eq!(
            error(&without_code).as_deref(),
            Some(Locale::En.t("login.totp_required"))
        );
        let confirmed = Form {
            totp_code: " 123456 ".into(),
            ..without_code
        };
        let Ok(Change::Update { update, .. }) = parse_form(Locale::En, &confirmed, "admin") else {
            panic!("the form is not valid");
        };
        assert_eq!(
            to_value(&update).unwrap(),
            json!({
                "role": "admin",
                "password": "new-password",
                "current_password": "old-password",
                "totp_code": "123456",
            })
        );
    }

    /// Source: RFC 3986 3.3 and 2.1. A `/` ends a path segment, so an id that holds one goes into
    /// the path as `%2F`. Without it the request names another path and the passkey stays.
    #[test]
    fn the_deletion_of_a_passkey_names_its_whole_id() {
        assert_eq!(
            passkey_deletion_url("rk/Gq+T="),
            format!("{API_ENDPOINT}/auth/passkey/rk%2FGq%2BT%3D/delete")
        );
    }

    #[test]
    fn the_list_names_the_proxies_and_the_path_encodes_the_username() {
        let entry = ProxyEntry {
            id: web(),
            proxy: Proxy {
                name: "Web".into(),
                ..Default::default()
            },
            source: None,
            status: None,
        };
        let entries = [entry];
        assert_eq!(proxies_label(Locale::En, None, &entries), "All proxies");
        assert_eq!(
            proxies_label(Locale::En, Some(&BTreeSet::new()), &entries),
            "No proxies"
        );
        let selected = BTreeSet::from([web()]);
        assert_eq!(proxies_label(Locale::En, Some(&selected), &entries), "Web");
        let unknown = BTreeSet::from(["other".parse().unwrap()]);
        assert_eq!(proxies_label(Locale::En, Some(&unknown), &entries), "other");

        assert_eq!(path_segment("a.b@c-d_e~1"), "a.b@c-d_e~1");
        assert_eq!(path_segment("a#b%ç"), "a%23b%25%C3%A7");
        assert_eq!(parse_role("editor"), Role::Editor);
        assert_eq!(parse_role("owner"), Role::Viewer);
        assert_eq!(role_key(Role::Admin), "accounts.role_admin");
    }
}
