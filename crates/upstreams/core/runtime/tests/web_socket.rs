//! What the conversations of `responses_session.rs` do not come to: the ends of
//! a cooldown and of the client's own connection, and URLs.

use std::sync::Arc;
use std::time::Duration;

use floway_http::{BoxFuture, HttpError, HttpHeaders, WebSocketConnection, WebSocketDialer};
use floway_upstream_runtime::web_socket::{WebSocketSlot, to_web_socket_url};
use floway_upstream_shared::record::{UpstreamRecord, UpstreamSnapshot};

struct NoDialer;

impl WebSocketDialer for NoDialer {
    fn connect(&self, _: String, _: Vec<(String, String)>) -> BoxFuture<'_, Result<WebSocketConnection, HttpError>> {
        unreachable!()
    }
}

#[tokio::test(start_paused = true)]
async fn a_cooldown_ends() {
    let slot = WebSocketSlot::default();
    slot.cool_down("a", Duration::from_secs(300));
    tokio::time::advance(Duration::from_millis(299_999)).await;
    assert!(slot.is_cooling_down("a"));
    assert!(!slot.is_cooling_down("b"));
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(!slot.is_cooling_down("a"));
}

#[tokio::test]
async fn a_closed_slot_opens_nothing() {
    let slot = Arc::new(WebSocketSlot::default());
    slot.cool_down("a", Duration::from_secs(300));
    slot.close();
    assert!(!slot.is_cooling_down("a"));
    slot.cool_down("a", Duration::from_secs(300));
    assert!(!slot.is_cooling_down("a"));

    let record: UpstreamRecord = serde_json::from_value(serde_json::json!({
        "id": "u", "kind": "custom", "name": "U", "enabled": true, "usageRefreshIntervalMinutes": 0, "sortOrder": 0,
        "createdAt": "", "updatedAt": "", "config": {}, "state": null, "optionOverrides": {},
        "disabledPublicModelIds": [], "proxyFallbackList": [], "modelPrefix": null, "hue": 0
    }))
    .unwrap();
    let upstream = UpstreamSnapshot::new(&record, 1);
    let headers = HttpHeaders::new();
    let acquired = slot.acquire(&NoDialer, &upstream, "openaiResponses", "a", "wss://up.test/", &headers);
    let error = acquired.await.err().unwrap();
    assert_eq!(error.to_string(), "Inbound WebSocket connection is closed");
}

#[test]
fn urls_keep_all_but_their_scheme() {
    let url = |url| to_web_socket_url(url).map_err(|error| error.to_string());
    assert_eq!(
        url("https://up.test:8443/v1/responses?a=b").unwrap(),
        "wss://up.test:8443/v1/responses?a=b"
    );
    assert_eq!(url("http://up.test/v1").unwrap(), "ws://up.test/v1");
    assert_eq!(url("ws://up.test/v1").unwrap(), "ws://up.test/v1");
    assert_eq!(
        url("ftp://up.test/").unwrap_err(),
        "Cannot convert URL with protocol \"ftp:\" to WebSocket URL"
    );
    assert_eq!(url("up.test").unwrap_err(), "Invalid URL");
}
