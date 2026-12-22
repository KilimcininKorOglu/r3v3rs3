//! The notice of an app whose saved settings differ from those of its running deployment, with
//! the button that deploys them.

use crate::components::action_button::play_icon;
use crate::components::button::{Button, ButtonKind, ButtonSize};
use r3v3rs3_api::i18n::Locale;
use r3v3rs3_api::platform::AppEntry;
use yew::prelude::*;

/// The text of the notice. After a rollback a deployment would end the rollback, so the text
/// says that.
fn message_key(app: &AppEntry) -> Option<&'static str> {
    match (app.deploy_needed, app.running_rollback) {
        (false, _) => None,
        (true, false) => Some("apps.deploy_needed"),
        (true, true) => Some("apps.deploy_needed_rollback"),
    }
}

/// The notice, or nothing when the running deployment has the saved settings.
pub fn deploy_needed_notice(
    locale: Locale,
    app: &AppEntry,
    on_deploy: Callback<MouseEvent>,
) -> Html {
    let Some(key) = message_key(app) else {
        return html! {};
    };
    html! {
        <div role="status" class="mb-4 p-4 rounded-lg bg-amber-50 dark:bg-amber-950/40 border border-amber-200 dark:border-amber-800 flex items-center justify-between flex-wrap gap-3">
            <p class="text-sm text-amber-800 dark:text-amber-200">{locale.t(key)}</p>
            <Button kind={ButtonKind::Success} size={ButtonSize::Sm} onclick={on_deploy}>
                { play_icon() }
                {locale.t("apps.deploy")}
            </Button>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn app(deploy_needed: bool, running_rollback: bool) -> AppEntry {
        serde_json::from_value(json!({
            "id": "abc-def",
            "name": "shop",
            "target": "local",
            "spec": {"source": {"type": "image", "image": "nginx:1.27"}, "port": 80},
            "git_token_set": false,
            "webhook_secret_set": false,
            "deploy_needed": deploy_needed,
            "running_rollback": running_rollback,
            "created_at": 0,
            "updated_at": 0,
        }))
        .unwrap()
    }

    /// The decision of the user: after a rollback the notice has its own text, because the
    /// Deploy button brings back the settings that the user rolled back.
    #[test]
    fn a_rollback_has_its_own_notice() {
        assert_eq!(message_key(&app(false, false)), None);
        assert_eq!(message_key(&app(false, true)), None);
        let changed = message_key(&app(true, false)).unwrap();
        let rolled_back = message_key(&app(true, true)).unwrap();
        for locale in [Locale::En, Locale::Tr] {
            assert_ne!(locale.t(changed), changed, "a missing text");
            assert_ne!(locale.t(rolled_back), rolled_back, "a missing text");
            assert_ne!(locale.t(changed), locale.t(rolled_back));
        }
    }
}
