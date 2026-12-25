use super::state::ServerState;
use crate::accounts::{Caller, Permission};
use crate::audit::AuditRecord;
use r3v3rs3_api::error::Error;
use r3v3rs3_api::id::ShortId;
use std::any::Any;

pub use crate::command::ErasedRpcMethod;

pub mod access_lists;
pub mod accounts;
pub mod acme;
pub mod auth;
pub mod certs;
pub mod config;
pub mod discovery;
pub mod dns_credential;
pub mod error_page_themes;
pub mod firewall;
pub mod geoip;
pub mod ports;
pub mod proxies;
pub mod quarantine;
pub mod workers;

/// A change of some fields of a stored setting. The method that carries it runs it inside the
/// server loop on the value of that moment, so a change that another caller saved after the
/// first read of this caller stays.
pub type Patch<T> = Box<dyn FnOnce(&mut T) -> Result<(), Error> + Send + Sync>;

/// The methods return plain `Send` futures instead of `#[async_trait]` boxes: the
/// `Self: 'async_trait` bound of a boxed future gave each implementation its own trait
/// environment, so the compiler proved `ServerState: Send` from scratch for each of them.
pub trait RpcMethod: Any + Send + Sync + Sized {
    type Output: Any + Send + Sync;
    /// Whether the method changes the stored state. Such a method runs only when the storage can
    /// write.
    const MUTATES: bool = false;
    /// What the caller needs to run the method. A method that changes the stored state needs
    /// `Edit` unless it sets another permission.
    const PERMISSION: Permission = if Self::MUTATES {
        Permission::Edit
    } else {
        Permission::Read
    };
    /// Whether the method reads the platform or can restart it. Such a method waits for the end of
    /// a restart that runs, so it gets the new platform and two restarts never overlap.
    const WAITS_FOR_PLATFORM: bool = false;
    fn call(
        self,
        _state: &mut ServerState,
    ) -> impl Future<Output = Result<Self::Output, Error>> + Send {
        async { unimplemented!() }
    }

    fn call_with_caller(
        self,
        state: &mut ServerState,
        _caller: &Caller,
    ) -> impl Future<Output = Result<Self::Output, Error>> + Send {
        self.call(state)
    }

    /// The proxy that the method reads or changes. The method fails with `IdNotFound` for a caller
    /// that does not see the proxy.
    fn proxy_scope(&self) -> Option<ShortId> {
        None
    }

    /// The audit log entry of a successful call. A method that changes nothing has none.
    fn audit(&self) -> Option<AuditRecord> {
        None
    }

    /// Removes the parts of the output that the caller does not see.
    fn restrict(output: Self::Output, _caller: &Caller) -> Self::Output {
        output
    }
}

pub struct RpcWrapper<T: RpcMethod> {
    inner: Option<T>,
}

impl<T> RpcWrapper<T>
where
    T: RpcMethod,
{
    pub fn new(inner: T) -> Self {
        Self { inner: Some(inner) }
    }
}

#[async_trait::async_trait]
impl<T> ErasedRpcMethod for RpcWrapper<T>
where
    T: RpcMethod,
{
    async fn call(
        &mut self,
        state: &mut (dyn Any + Send),
        caller: &Caller,
    ) -> Result<Box<dyn Any + Send + Sync>, Error> {
        let state = state
            .downcast_mut::<ServerState>()
            .ok_or(Error::FailedToInvokeRpc)?;
        let this = self.inner.take().ok_or(Error::FailedToInvokeRpc)?;
        <T as RpcMethod>::call_with_caller(this, state, caller)
            .await
            .map(|output| Box::new(T::restrict(output, caller)) as Box<dyn Any + Send + Sync>)
    }

    fn mutates(&self) -> bool {
        T::MUTATES
    }

    fn permission(&self) -> Permission {
        T::PERMISSION
    }

    fn proxy_scope(&self) -> Option<ShortId> {
        self.inner.as_ref().and_then(RpcMethod::proxy_scope)
    }

    fn waits_for_platform(&self) -> bool {
        T::WAITS_FOR_PLATFORM
    }

    fn audit(&self) -> Option<AuditRecord> {
        self.inner.as_ref().and_then(RpcMethod::audit)
    }
}

pub struct RpcCallback {
    pub id: usize,
    pub result: Result<Box<dyn Any + Send + Sync>, Error>,
}
