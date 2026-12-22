//! The routes that a vendor adds under `/api/upstreams/<kind>`. Port of
//! `createDynamicUpstreamActionRoutes` in `gateway/control-plane/src/routes.ts`.

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::routing::post;
use floway_gateway_catalog::UpstreamState;
use floway_gateway_repo::upstreams::StoredUpstreamRecord;
use floway_gateway_runtime::Caller;
use floway_http::BoxFuture;
use floway_upstream_control_plane::UpstreamControlPlanes;
use floway_upstream_control_plane::actions::{Action, ActionContext, ActionFault, ActionHost};
use floway_upstream_shared::record::UpstreamRecord;

use crate::access_control::check_full_upstream_action;
use crate::http::{Answer, ControlPlane, Fault, Service, bad_request, json_body, ok};
use crate::shared::save_upstreams::replace_upstream;

impl From<Fault> for ActionFault {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::Refused(status, body) => Self::Refused(status.as_u16(), body),
            Fault::Internal(error) => Self::Internal(error),
        }
    }
}

fn to_fault(fault: ActionFault) -> Fault {
    match fault {
        ActionFault::Refused(status, body) => match StatusCode::from_u16(status) {
            Ok(status) => Fault::Refused(status, body),
            Err(error) => error.into(),
        },
        ActionFault::Internal(error) => Fault::Internal(error),
    }
}

/// The gateway for the action of one request.
struct Host {
    control_plane: ControlPlane,
    caller: Caller,
}

impl ActionHost for Host {
    fn check_full_access(&self, upstream_id: &str) -> BoxFuture<'_, Result<(), ActionFault>> {
        let (user, id) = (self.caller.user.clone(), upstream_id.to_owned());
        Box::pin(async move {
            let check = move |repo: floway_gateway_repo::Ctx<'_>| check_full_upstream_action(repo, &user, &id);
            Ok(self.control_plane.call(check).await?)
        })
    }

    fn save_upstream(
        &self,
        previous: StoredUpstreamRecord,
        next: UpstreamRecord,
    ) -> BoxFuture<'_, Result<(), ActionFault>> {
        Box::pin(async move {
            let registry = self.control_plane.models.registry.clone();
            let saved = self
                .control_plane
                .call(move |repo| replace_upstream(repo, &registry, previous, next, None))
                .await?;
            saved.refresh_models(&self.control_plane.models)?;
            Ok(())
        })
    }
}

async fn run(action: Arc<Action>, control_plane: ControlPlane, caller: Caller, request: Request) -> Answer {
    let body = action.body.parse(Some(json_body(request).await?));
    let body = body.map_err(|issue| bad_request(issue.message))?;
    let context = ActionContext {
        repo: Arc::new(UpstreamState(control_plane.repo.clone())),
        dial: control_plane.dial.clone(),
        host: Arc::new(Host { control_plane, caller }),
    };
    let done = (action.run)(context, body.unwrap_or_default()).await;
    ok(&done.map_err(to_fault)?)
}

pub fn action_routes(vendors: &UpstreamControlPlanes) -> Router<ControlPlane> {
    let mut routes = Router::new();
    for vendor in vendors.iter() {
        for action in vendor.actions() {
            let path = format!("/api/upstreams/{}{}", vendor.kind(), action.path);
            let action = Arc::new(action);
            let handler = move |State(control_plane): Service, caller: Caller, request: Request| {
                run(action.clone(), control_plane, caller, request)
            };
            routes = routes.route(&path, post(handler));
        }
    }
    routes
}
