//! Error page themes.

use super::*;

impl ApiClient {
    pub async fn list_error_page_themes(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::error_page_theme::ErrorPageTheme> =
            self.get_json("/api/error-page-themes").await?;
        println!("{:<26} {:<28} {:<10} DESCRIPTION", "ID", "NAME", "PAGES");
        println!("{:-<26} {:-<28} {:-<10} {:-<30}", "", "", "", "");
        for item in &entries {
            println!(
                "{:<26} {:<28} {:<10} {}",
                item.id,
                item.name,
                item.pages.len(),
                item.description
            );
        }
        Ok(())
    }

    pub async fn get_error_page_theme(&self, id: &str) -> anyhow::Result<()> {
        let res = self
            .request(Method::GET, &format!("/api/error-page-themes/{id}"), None)
            .await?;
        print_json(&res)
    }

    pub async fn add_error_page_theme(&self, payload: &str) -> anyhow::Result<()> {
        let theme: r3v3rs3_api::error_page_theme::ErrorPageTheme = load_typed_payload(payload)?;
        let res = self
            .request(
                Method::POST,
                "/api/error-page-themes",
                Some(&serde_json::to_value(&theme)?),
            )
            .await?;
        println!("error-page-theme added");
        print_json(&res)
    }

    pub async fn update_error_page_theme(&self, id: &str, payload: &str) -> anyhow::Result<()> {
        let theme: r3v3rs3_api::error_page_theme::ErrorPageTheme = load_typed_payload(payload)?;
        let res = self
            .request(
                Method::PUT,
                &format!("/api/error-page-themes/{id}"),
                Some(&serde_json::to_value(&theme)?),
            )
            .await?;
        println!("error-page-theme/{id} updated");
        print_json(&res)
    }

    pub async fn delete_error_page_theme(&self, id: &str) -> anyhow::Result<()> {
        self.request(
            Method::DELETE,
            &format!("/api/error-page-themes/{id}"),
            None,
        )
        .await?;
        println!("error-page-theme/{id} deleted");
        Ok(())
    }

    pub async fn reset_error_page_themes(&self) -> anyhow::Result<()> {
        let res = self
            .request(Method::POST, "/api/error-page-themes/reset-defaults", None)
            .await?;
        println!("error-page-themes reset to defaults");
        print_json(&res)
    }
}
