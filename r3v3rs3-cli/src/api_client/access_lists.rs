//! Access lists.

use super::*;

impl ApiClient {
    pub async fn list_acls(&self) -> anyhow::Result<()> {
        let entries: Vec<r3v3rs3_api::access_list::AccessListEntry> =
            self.get_json("/api/access_lists").await?;
        println!("{:<26} {:<30} RULES", "ID", "NAME");
        println!("{:-<26} {:-<30} {:-<10}", "", "", "");
        for item in &entries {
            let rules = item.list.ip_filter.allow.len() + item.list.ip_filter.deny.len();
            println!("{:<26} {:<30} {}", item.id, item.list.name, rules);
        }
        Ok(())
    }

    pub async fn get_acl(&self, id: &str) -> anyhow::Result<()> {
        let entry: serde_json::Value = self.get_json(&format!("/api/access_lists/{id}")).await?;
        print_json(&entry)
    }

    pub async fn add_acl(&self, payload: &str) -> anyhow::Result<()> {
        let list: r3v3rs3_api::access_list::AccessList = load_typed_payload(payload)?;
        let res = self
            .request(
                Method::POST,
                "/api/access_lists",
                Some(&serde_json::to_value(&list)?),
            )
            .await?;
        println!("access-list added");
        print_json(&res)
    }

    pub async fn update_acl(&self, id: &str, payload: &str) -> anyhow::Result<()> {
        let list: r3v3rs3_api::access_list::AccessList = load_typed_payload(payload)?;
        let res = self
            .request(
                Method::PUT,
                &format!("/api/access_lists/{id}"),
                Some(&serde_json::to_value(&list)?),
            )
            .await?;
        println!("access-list/{id} updated");
        print_json(&res)
    }

    pub async fn delete_acl(&self, id: &str) -> anyhow::Result<()> {
        self.request(Method::DELETE, &format!("/api/access_lists/{id}"), None)
            .await?;
        println!("access-list/{id} deleted");
        Ok(())
    }
}
