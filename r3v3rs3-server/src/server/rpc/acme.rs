use super::RpcMethod;
use crate::{
    audit::AuditRecord,
    certs::{
        acme::{AcmeAccount, AcmeEntry},
        dns,
    },
    server::state::ServerState,
};
use r3v3rs3_api::{
    acme::{Acme, AcmeConfig, AcmeInfo},
    audit::AuditAction,
    error::Error,
    id::ShortId,
};

pub struct GetAcmeList;

impl RpcMethod for GetAcmeList {
    type Output = Vec<AcmeInfo>;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        Ok(state
            .acmes
            .entries()
            .map(|acme| acme.info(&state.certs))
            .collect())
    }
}

pub struct GetAcme {
    pub id: ShortId,
}

impl RpcMethod for GetAcme {
    type Output = AcmeInfo;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        get_entry(state, self.id).map(|acme| acme.info(&state.certs))
    }
}

/// The CNAME records of an ACME entry. The caller checks them outside the server loop, because the
/// DNS server can take seconds for each name.
pub struct GetAcmeCnameInstructions {
    pub id: ShortId,
}

impl RpcMethod for GetAcmeCnameInstructions {
    type Output = Vec<r3v3rs3_api::acme::AcmeCnameInstruction>;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        get_entry(state, self.id).map(|entry| entry.acme.cname_instructions())
    }
}

fn get_entry(state: &ServerState, id: ShortId) -> Result<&AcmeEntry, Error> {
    state
        .acmes
        .get(id)
        .ok_or_else(|| Error::IdNotFound { id: id.to_string() })
}

async fn check_acme(state: &ServerState, acme: &Acme) -> Result<(), Error> {
    acme.validate()?;
    if let Some(id) = acme.dns_credential {
        // The reference has to name a credential, so a typo fails at once.
        let credentials = state.storage.load_dns_credentials().await?;
        if !credentials.iter().any(|known| known.id == id) {
            return Err(Error::DnsCredentialNotFound {
                name: id.to_string(),
            });
        }
    }
    dns::check_exec_provider(acme.dns_provider.as_ref(), &state.config().acme_exec)
}

/// Checks a new ACME entry and the permission of the caller before the caller creates the account
/// at the ACME server.
pub struct CheckAcme {
    pub acme: Acme,
}

impl RpcMethod for CheckAcme {
    type Output = ();
    const MUTATES: bool = true;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        check_acme(state, &self.acme).await
    }
}

/// Adds an ACME entry. The caller creates the account outside the server loop, because the ACME
/// server can take minutes to answer.
pub struct AddAcme {
    pub account: AcmeAccount,
}

impl RpcMethod for AddAcme {
    type Output = ();
    const MUTATES: bool = true;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        // The settings can change while the ACME server creates the account.
        check_acme(state, &self.account.acme).await?;
        let entry = AcmeEntry::from((state.generate_id(), self.account));
        state.storage.save_acme(&entry).await?;
        state.acmes.add(entry)?;
        state.update_acmes().await;
        Ok(())
    }

    /// The server adds the generated id to the entry.
    fn audit(&self) -> Option<AuditRecord> {
        let names = self
            .account
            .acme
            .identifiers
            .iter()
            .map(ToString::to_string);
        let summary = names.collect::<Vec<_>>().join(", ");
        Some(AuditRecord::new(AuditAction::CreateAcme).summary(summary))
    }
}

pub struct UpdateAcme {
    pub id: ShortId,
    pub config: AcmeConfig,
}

impl RpcMethod for UpdateAcme {
    type Output = ();
    const MUTATES: bool = true;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        self.config.validate()?;
        let mut entry = get_entry(state, self.id)?.clone();
        entry.acme.config = self.config;
        state.storage.save_acme(&entry).await?;
        state.acmes.update(self.id, entry.acme.config)?;
        state.update_acmes().await;
        Ok(())
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(AuditRecord::new(AuditAction::UpdateAcme).id(self.id))
    }
}

pub struct DeleteAcme {
    pub id: ShortId,
}

/// Orders the certificates of an ACME entry again at once.
pub struct RequestAcme {
    pub id: ShortId,
}

impl RpcMethod for RequestAcme {
    type Output = ();
    const MUTATES: bool = true;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        state.request_acme_now(self.id).await
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(AuditRecord::new(AuditAction::RequestAcme).id(self.id))
    }
}

impl RpcMethod for DeleteAcme {
    type Output = ();
    const MUTATES: bool = true;

    async fn call(self, state: &mut ServerState) -> Result<Self::Output, Error> {
        get_entry(state, self.id)?;
        state.storage.delete_acme(self.id).await?;
        state.acmes.delete(self.id)?;
        state.update_acmes().await;
        Ok(())
    }

    fn audit(&self) -> Option<AuditRecord> {
        Some(AuditRecord::new(AuditAction::DeleteAcme).id(self.id))
    }
}
