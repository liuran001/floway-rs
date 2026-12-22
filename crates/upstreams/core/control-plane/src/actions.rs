//! The routes a vendor adds under `/api/upstreams/<kind>`, such as signing in
//! or reading a quota. Port of `UpstreamControlPlaneRouteDeps` in
//! `registration.ts` and of `helpers.ts` in `upstreams/core/control-plane/src`.
//!
//! The dashboard sends the upstream as its form has it, saved or not. What an
//! action makes of a saved one is stored too; for one that is yet to be created
//! it is only told.

use std::sync::Arc;

use anyhow::Result;
use floway_gateway_dial::{DialEnvironment, DialPolicyError, RequestDial, UpstreamDialTarget};
use floway_gateway_repo::upstreams::StoredUpstreamRecord;
use floway_http::{BoxFuture, Fetcher};
use floway_schema::Schema;
use floway_upstream_runtime::services::UpstreamRuntimeRepo;
use floway_upstream_shared::proxy_fallback_list::ProxyFallbackEntry;
use floway_upstream_shared::record::UpstreamRecord;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// Why an action does not do what it was asked to.
#[derive(Debug)]
pub enum ActionFault {
    /// A status and a JSON body.
    Refused(u16, Value),
    Internal(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for ActionFault {
    fn from(error: E) -> Self {
        Self::Internal(error.into())
    }
}

/// `c.json({ error }, status)`.
pub fn refused(status: u16, error: impl ToString) -> ActionFault {
    ActionFault::Refused(status, json!({ "error": error.to_string() }))
}

/// What an action answers with status 200.
pub type ActionResult = Result<Value, ActionFault>;

type Run = Box<dyn Fn(ActionContext, Value) -> BoxFuture<'static, ActionResult> + Send + Sync>;

pub struct Action {
    /// After `/api/upstreams/<kind>`.
    pub path: &'static str,
    pub body: Schema,
    pub run: Run,
}

impl Action {
    /// `run` gets a body that `schema` accepts.
    pub fn new<T, F>(
        path: &'static str,
        schema: Schema,
        run: impl Fn(ActionContext, T) -> F + Send + Sync + 'static,
    ) -> Self
    where
        T: DeserializeOwned,
        F: Future<Output = ActionResult> + Send + 'static,
    {
        Self {
            path,
            body: schema,
            run: Box::new(move |context, body| match serde_json::from_value(body) {
                Ok(body) => Box::pin(run(context, body)),
                Err(error) => Box::pin(async move { Err(error.into()) }),
            }),
        }
    }
}

/// `upstreamRecordEnvelope`: the upstream as the form has it.
#[derive(Debug, Clone, Deserialize)]
pub struct Draft {
    /// Empty until it is created.
    pub id: String,
    pub kind: String,
    #[serde(default)]
    pub config: Value,
    #[serde(default)]
    pub state: Value,
    pub proxy_fallback_list: Option<Vec<ProxyFallbackEntry>>,
}

impl Draft {
    pub fn is_saved(&self) -> bool {
        !self.id.is_empty()
    }
}

/// `recordOnlyBody`.
#[derive(Debug, Clone, Deserialize)]
pub struct DraftBody {
    pub record: Draft,
}

/// What the gateway does for an action.
pub trait ActionHost: Send + Sync {
    /// `fullUpstreamActionError`: whether the caller may act on the whole of
    /// an upstream; an empty id stands for creating one.
    fn check_full_access(&self, upstream_id: &str) -> BoxFuture<'_, Result<(), ActionFault>>;

    /// `saveUpstream`: stores an edit unless the upstream changed since
    /// `previous` was read, and lists its models again if that may change them.
    fn save_upstream(
        &self,
        previous: StoredUpstreamRecord,
        next: UpstreamRecord,
    ) -> BoxFuture<'_, Result<(), ActionFault>>;
}

#[derive(Clone)]
pub struct ActionContext {
    pub host: Arc<dyn ActionHost>,
    pub repo: Arc<dyn UpstreamRuntimeRepo>,
    pub dial: DialEnvironment,
}

impl ActionContext {
    /// `Date.now()`.
    pub fn now_ms(&self) -> i64 {
        self.dial.repo.now_ms()
    }

    pub async fn stored(&self, id: &str) -> Result<Option<StoredUpstreamRecord>> {
        let id = id.to_owned();
        self.dial.repo.call(move |repo| repo.upstreams().get_by_id(&id)).await
    }

    /// `resolveControlPlaneFetcher`. The list of the form goes before the
    /// stored one, and must name proxies that exist. As it is not saved, what
    /// comes of dialing with it says nothing of the saved upstream's proxies.
    pub async fn fetcher(
        &self,
        list: Option<&[ProxyFallbackEntry]>,
        upstream_id: Option<&str>,
    ) -> Result<Arc<dyn Fetcher>, DialPolicyError> {
        if let Some(list) = list {
            return self.dial.detached_fetcher(list).await;
        }
        let stored = match upstream_id.filter(|id| !id.is_empty()) {
            Some(id) => self.stored(id).await?,
            None => None,
        };
        match stored {
            Some(stored) => {
                let target = UpstreamDialTarget {
                    id: stored.record.id,
                    proxy_fallback_list: stored.record.proxy_fallback_list,
                };
                Ok(RequestDial::new(self.dial.clone()).fetcher(&target).await?)
            }
            None => self.dial.detached_fetcher(&[]).await,
        }
    }
}
