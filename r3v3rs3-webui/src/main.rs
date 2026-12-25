#![forbid(unsafe_code)]
#![recursion_limit = "1024"]

use auth::LoginQuery;
use components::footer::Footer;
use components::navbar::Navbar;
use components::sidebar::Sidebar;
use components::update_banner::UpdateBanner;
use r3v3rs3_api::i18n::Locale;
use store::SessionStore;
use yew::prelude::*;
use yew_router::prelude::*;
use yewdux::prelude::*;

mod auth;
mod browser;
mod components;
mod dialog;
mod event;
mod format;
mod i18n;
mod pages;
mod preferences;
mod store;

const API_ENDPOINT: &str = "/api";

/// The result of the session check that runs before a page renders.
#[derive(Clone, Copy, PartialEq)]
enum Auth {
    Pending,
    SignedIn,
    SignedOut,
}

#[function_component(App)]
pub fn app() -> Html {
    event::use_event_subscriber();
    html! {
        <BrowserRouter>
            <Shell />
        </BrowserRouter>
    }
}

/// The layout and the auth gate. It lives inside the router, because the redirect of a
/// signed-out client needs the router context.
#[function_component(Shell)]
fn shell() -> Html {
    let navigator = use_navigator();
    let route = use_route::<pages::Route>();
    let auth = use_state(|| Auth::Pending);
    let (_, set_session) = use_store::<SessionStore>();
    {
        let auth = auth.clone();
        let set_session = set_session.clone();
        use_effect_with((), move |_| {
            wasm_bindgen_futures::spawn_local(async move {
                match auth::check_session().await {
                    auth::SessionState::Active(info) => {
                        // The sidebar hides the platform group while the platform is off and
                        // the banner names the newest release, so the app information travels
                        // with the session.
                        let (platform_enabled, update_available) = auth::get_session_flags().await;
                        crate::format::set_display_timezone(&info.display_timezone);
                        set_session.set(SessionStore {
                            display_timezone: info.display_timezone.clone(),
                            info: Some(info),
                            platform_enabled,
                            update_available,
                        });
                        auth.set(Auth::SignedIn);
                    }
                    auth::SessionState::SignedOut | auth::SessionState::Unreachable => {
                        auth.set(Auth::SignedOut)
                    }
                }
            });
            || {}
        });
    }
    use_signed_out_redirect(&auth, &set_session, &navigator, &route);
    // Only a signed-in client sees a page, and the sign-in page is the only page a
    // signed-out client sees. The server already refuses the shell of every other
    // route to a signed-out navigation; this covers the routes inside the SPA.
    if *auth != Auth::SignedIn && route.as_ref() != Some(&pages::Route::Login) {
        return html!();
    }
    html! {
        <div class="min-h-screen flex flex-col">
            <Navbar />
            <div class="w-full max-w-[1680px] mx-auto px-4 sm:px-6 py-4 flex-1 flex gap-6">
                <Sidebar />
                <main class="flex-1 min-w-0">
                    <UpdateBanner />
                    <Switch<pages::Route> render={pages::switch} />
                </main>
            </div>
            <Footer />
        </div>
    }
}

fn setup_panic_handler() {
    std::panic::set_hook(Box::new(|info| {
        console_error_panic_hook::hook(info);
        render_panic_overlay();
    }));
}

fn render_panic_overlay() {
    let Some(window) = web_sys::window() else {
        return;
    };
    let Some(document) = window.document() else {
        return;
    };
    let Some(body) = document.body() else { return };
    if document
        .get_element_by_id("r3v3rs3-panic-overlay")
        .is_some()
    {
        return;
    }
    let Ok(overlay) = document.create_element("div") else {
        return;
    };
    overlay.set_id("r3v3rs3-panic-overlay");
    let _ = overlay.set_attribute(
        "class",
        "fixed inset-0 z-50 flex items-center justify-center bg-black/80 p-4 text-white",
    );
    overlay.set_inner_html(&panic_overlay_html(preferences::stored_locale()));
    let _ = body.append_child(&overlay);
}

/// The content of the overlay that a panic shows, in the language of the panel.
fn panic_overlay_html(locale: Locale) -> String {
    let text = |key: &str| r3v3rs3_api::error_page_theme::escape_html(locale.t(key));
    format!(
        r#"<div class="bg-neutral-800 rounded-lg p-6 max-w-md w-full border border-red-500 shadow-xl text-center"><h2 class="text-xl font-bold text-red-400 mb-2">{}</h2><p class="text-neutral-300 mb-4">{}</p><button onclick="window.location.reload()" class="px-4 py-2 bg-primary-600 hover:bg-primary-700 text-white rounded-lg font-medium">{}</button></div>"#,
        text("common.app_error_title"),
        text("common.app_error_body"),
        text("common.app_error_reload"),
    )
}

fn main() {
    setup_panic_handler();
    yew::Renderer::<App>::new().render();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every text of the panel follows the language cookie, so a Turkish panel must not show the
    /// English overlay after a panic. The reload button must stay, because it is the only way
    /// out of the overlay.
    #[test]
    fn the_panic_overlay_is_in_the_language_of_the_panel() {
        let html = panic_overlay_html(Locale::Tr);
        for english in ["Application Error", "An unexpected error", "Reload Page"] {
            assert!(!html.contains(english), "{english}");
        }
        for key in [
            "common.app_error_title",
            "common.app_error_body",
            "common.app_error_reload",
        ] {
            assert_ne!(Locale::Tr.t(key), Locale::En.t(key), "{key}");
            assert!(html.contains(Locale::Tr.t(key)), "{key}");
        }
        assert!(html.contains(r#"onclick="window.location.reload()""#));
    }
}

/// Sends a client that the session store says is signed out to the sign-in page. A sign-in
/// that just finished has changed the session behind the stale state, so the redirect waits
/// for a fresh answer first and trusts a new session.
#[hook]
fn use_signed_out_redirect(
    auth: &UseStateHandle<Auth>,
    set_session: &Dispatch<SessionStore>,
    navigator: &Option<Navigator>,
    route: &Option<pages::Route>,
) {
    let navigator = navigator.clone();
    let route = route.clone();
    let auth = auth.clone();
    let set_session = set_session.clone();
    use_effect_with((auth.clone(), route), move |(auth, route)| {
        if **auth == Auth::SignedOut
            && route.as_ref() != Some(&pages::Route::Login)
            && let Some(navigator) = navigator.as_ref()
        {
            let navigator = navigator.clone();
            let route = route.clone();
            let auth = auth.clone();
            let set_session = set_session.clone();
            wasm_bindgen_futures::spawn_local(async move {
                match auth::check_session().await {
                    auth::SessionState::Active(info) => {
                        let (platform_enabled, update_available) = auth::get_session_flags().await;
                        crate::format::set_display_timezone(&info.display_timezone);
                        set_session.set(SessionStore {
                            display_timezone: info.display_timezone.clone(),
                            info: Some(info),
                            platform_enabled,
                            update_available,
                        });
                        auth.set(Auth::SignedIn);
                    }
                    // An unreachable server holds the page instead of ending the session: the
                    // browser aborts the in-flight requests of a page that navigates away, and
                    // such a killed check is not a sign-out.
                    auth::SessionState::SignedOut => {
                        navigator
                            .replace_with_query(&pages::Route::Login, &LoginQuery::new(route))
                            .ok();
                    }
                    auth::SessionState::Unreachable => {}
                }
            });
        }
        || {}
    });
}
