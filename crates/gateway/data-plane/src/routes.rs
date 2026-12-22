//! Port of `gateway/data-plane/src/routes.ts` and of
//! `PUBLIC_DATA_PLANE_ROUTES`.

use std::sync::Arc;

use axum::Router;
use axum::extract::Request;
use axum::routing::{MethodFilter, on};

use crate::hosts::http::Route;
use crate::hosts::websocket::WebSocketRoute;
use crate::pipelines::alpha_search::alpha_search;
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

macro_rules! route {
    ($run:path, $render_error:path) => {
        Route {
            run: |services, request| Box::pin($run(services, request)),
            render_error: $render_error,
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
    mount(
        &["/v1/alpha/search", "/alpha/search"],
        route!(alpha_search, render_openai_host_error),
    );
    mount(
        &["/v1/chat/completions", "/chat/completions"],
        route!(openai_chat_completions, render_openai_host_error),
    );
    let responses = ["/v1/responses", "/responses"];
    mount(&responses, route!(openai_responses, render_openai_host_error));
    mount(
        &["/v1/responses/compact", "/responses/compact"],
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
        &["/v1/images/generations", "/images/generations"],
        route!(openai_images_generations, render_openai_host_error),
    );
    mount(
        &["/v1/images/edits", "/images/edits"],
        route!(openai_images_edits, render_openai_host_error),
    );
    for path in responses {
        let environment = environment.clone();
        let serve = move |request: Request| RESPONSES_WEBSOCKET.serve(environment.clone(), request);
        router = router.route(path, on(MethodFilter::GET, serve));
    }
    router
}
