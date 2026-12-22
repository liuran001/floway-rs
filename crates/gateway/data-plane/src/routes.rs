//! Port of `gateway/data-plane/src/routes.ts` and of
//! `PUBLIC_DATA_PLANE_ROUTES`.

use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::routing::{MethodFilter, on};
use floway_protocols::decision::DecisionProtocol;
use floway_protocols::rerank::RerankProtocol;

use crate::hosts::http::{ListingRoute, Route};
use crate::hosts::websocket::WebSocketRoute;
use crate::models::{is_gemini_client, serve_gemini_model_info, serve_models};
use crate::pipelines::alpha_search::alpha_search;
use crate::pipelines::audio::openai_audio_transcriptions;
use crate::pipelines::chat::anthropic_messages::anthropic_messages;
use crate::pipelines::chat::anthropic_messages::count_tokens::anthropic_messages_count_tokens;
use crate::pipelines::chat::anthropic_messages::errors::render_host_error as render_anthropic_messages_host_error;
use crate::pipelines::chat::gemini_generate_content::errors::render_host_error as render_gemini_host_error;
use crate::pipelines::chat::gemini_generate_content::gemini_generate_content;
use crate::pipelines::chat::openai_chat_completions::openai_chat_completions;
use crate::pipelines::chat::openai_responses::{
    REASONING_INCLUDED, openai_responses, openai_responses_compact, openai_responses_websocket,
};
use crate::pipelines::common::openai_errors::render_openai_host_error;
use crate::pipelines::common::services::Environment;
use crate::pipelines::completions::openai_completions;
use crate::pipelines::embeddings::openai_embeddings;
use crate::pipelines::image::{openai_images_edits, openai_images_generations};
use crate::pipelines::{decision, rerank};

macro_rules! route {
    ($run:path, $render_error:path) => {
        Route {
            run: |services, request| Box::pin($run(services, request)),
            render_error: $render_error,
        }
    };
}

/// A route whose handlers take the client's dialect.
macro_rules! dialect {
    ($run:path, $render_error:path, $source:expr) => {
        Route {
            run: |services, request| Box::pin($run($source, services, request)),
            render_error: |error| $render_error($source, error),
        }
    };
}

const RESPONSES_WEBSOCKET: WebSocketRoute = WebSocketRoute {
    run: openai_responses_websocket,
    headers: &[REASONING_INCLUDED],
    render_error: render_openai_host_error,
};

/// `mountDataPlane`.
pub fn data_plane_routes(environment: Arc<Environment>) -> Router {
    let mut router = Router::new();
    let mut mount = |paths: &[&str], route: Route| {
        for path in paths {
            let environment = environment.clone();
            let serve = move |request: Request| route.serve(environment.clone(), request);
            router = std::mem::take(&mut router).route(path, on(MethodFilter::POST, serve));
        }
    };
    // Codex model-provider compatibility namespace. Codex appends `models`,
    // `responses`, `responses/compact`, `images/generations`, `images/edits`,
    // and `search` to this base; the `azure-api.` marker retains remote
    // compaction while provider-scoped command auth reads the Floway token.
    // <https://github.com/openai/codex/blob/1bbdb32789e1f79932df44941236ea3658f6e965/codex-rs/codex-api/src/endpoint/models.rs#L31-L43>
    // <https://github.com/openai/codex/blob/1bbdb32789e1f79932df44941236ea3658f6e965/codex-rs/codex-api/src/endpoint/responses.rs#L100-L102>
    // <https://github.com/openai/codex/blob/1bbdb32789e1f79932df44941236ea3658f6e965/codex-rs/codex-api/src/endpoint/compact.rs#L31-L57>
    // <https://github.com/openai/codex/blob/1bbdb32789e1f79932df44941236ea3658f6e965/codex-rs/codex-api/src/endpoint/images.rs#L33-L70>
    // <https://github.com/openai/codex/blob/2e1607ee2fa8099a233df7437adee5f16a741905/codex-rs/codex-api/src/endpoint/search.rs#L31-L47>
    // <https://github.com/openai/codex/blob/1bbdb32789e1f79932df44941236ea3658f6e965/codex-rs/codex-api/src/provider.rs#L106-L126>
    // <https://github.com/openai/codex/blob/1bbdb32789e1f79932df44941236ea3658f6e965/codex-rs/core/src/client.rs#L890-L906>
    // <https://github.com/openai/codex/blob/1bbdb32789e1f79932df44941236ea3658f6e965/codex-rs/models-manager/src/manager.rs#L394-L415>
    // <https://github.com/openai/codex/blob/1bbdb32789e1f79932df44941236ea3658f6e965/codex-rs/model-provider/src/auth.rs#L166-L196>
    mount(
        &["/v1/alpha/search", "/alpha/search", "/azure-api.codex/alpha/search"],
        route!(alpha_search, render_openai_host_error),
    );
    mount(
        &["/v1/chat/completions", "/chat/completions"],
        route!(openai_chat_completions, render_openai_host_error),
    );
    let responses = ["/v1/responses", "/responses", "/azure-api.codex/responses"];
    mount(&responses, route!(openai_responses, render_openai_host_error));
    mount(
        &[
            "/v1/responses/compact",
            "/responses/compact",
            "/azure-api.codex/responses/compact",
        ],
        route!(openai_responses_compact, render_openai_host_error),
    );
    mount(
        &["/v1/messages", "/messages"],
        route!(anthropic_messages, render_anthropic_messages_host_error),
    );
    mount(
        &["/v1/messages/count_tokens", "/messages/count_tokens"],
        route!(anthropic_messages_count_tokens, render_anthropic_messages_host_error),
    );
    mount(
        &["/v1/models/{*action}", "/v1beta/models/{*action}"],
        route!(gemini_generate_content, render_gemini_host_error),
    );
    mount(
        &["/v1/embeddings", "/embeddings"],
        route!(openai_embeddings, render_openai_host_error),
    );
    mount(
        &["/v1/completions", "/completions"],
        route!(openai_completions, render_openai_host_error),
    );
    mount(
        &[
            "/v1/images/generations",
            "/images/generations",
            "/azure-api.codex/images/generations",
        ],
        route!(openai_images_generations, render_openai_host_error),
    );
    mount(
        &["/v1/images/edits", "/images/edits", "/azure-api.codex/images/edits"],
        route!(openai_images_edits, render_openai_host_error),
    );
    mount(
        &["/v1/audio/transcriptions"],
        route!(openai_audio_transcriptions, render_openai_host_error),
    );
    mount(
        &["/v1/rerank"],
        dialect!(rerank::rerank, rerank::render_host_error, RerankProtocol::CohereV1),
    );
    mount(
        &["/v2/rerank"],
        dialect!(rerank::rerank, rerank::render_host_error, RerankProtocol::CohereV2),
    );
    mount(
        &["/jina/v1/rerank"],
        dialect!(rerank::rerank, rerank::render_host_error, RerankProtocol::JinaV1),
    );
    mount(
        &["/voyage/v1/rerank"],
        dialect!(rerank::rerank, rerank::render_host_error, RerankProtocol::VoyageV1),
    );
    mount(
        &["/v1/systemone"],
        dialect!(
            decision::decision,
            decision::render_host_error,
            DecisionProtocol::TypesafeSystemone
        ),
    );
    mount(
        &["/v1/decisions"],
        dialect!(
            decision::decision,
            decision::render_host_error,
            DecisionProtocol::OpenAIDecisions
        ),
    );
    mount(
        &["/v1beta/decisions"],
        dialect!(
            decision::decision,
            decision::render_host_error,
            DecisionProtocol::GeminiDecisions
        ),
    );
    let mut list = |paths: &[&str], route: ListingRoute| {
        for path in paths {
            let environment = environment.clone();
            let serve = move |request: Request| route.serve(environment.clone(), request);
            router = std::mem::take(&mut router).route(path, on(MethodFilter::GET, serve));
        }
    };
    let models = |render_error| ListingRoute {
        run: |environment, caller, parts| Box::pin(serve_models(environment, caller, parts)),
        render_error,
    };
    list(&["/azure-api.codex/models"], models(|_| render_openai_host_error));
    list(
        &["/v1/models", "/models", "/v1beta/models"],
        models(|headers| match is_gemini_client(headers) {
            true => render_gemini_host_error,
            false => render_openai_host_error,
        }),
    );
    list(
        &["/v1/models/{*action}", "/v1beta/models/{*action}"],
        ListingRoute {
            run: |environment, caller, parts| Box::pin(serve_gemini_model_info(environment, caller, parts)),
            render_error: |_| render_gemini_host_error,
        },
    );
    for path in responses {
        let environment = environment.clone();
        let serve = move |request: Request| RESPONSES_WEBSOCKET.serve(environment.clone(), request);
        router = router.route(path, on(MethodFilter::GET, serve));
    }
    router
}
