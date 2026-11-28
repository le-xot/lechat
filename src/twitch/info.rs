//! Title and category of a Twitch stream.
//!
//! The chat socket carries no stream metadata and Helix, the official REST
//! API, wants an app access token — which a read-only client cannot mint
//! without embedding a client secret. The web player's GraphQL endpoint answers
//! anonymous callers, so the header reads from there instead. It is an
//! unofficial API: when Twitch changes it, the header simply keeps the last
//! title it managed to load.

use anyhow::Result;
use serde_json::{Value, json};

use crate::model::StreamInfo;

/// Client id of the Twitch web player. Public, not a secret.
const CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const GQL_URL: &str = "https://gql.twitch.tv/gql";

const QUERY: &str = "query($login: String!) { user(login: $login) { \
    stream { title game { displayName } } \
    lastBroadcast { title game { displayName } } \
} }";

/// Twitch logins are case-insensitive and are written without `#`.
pub fn login(channel: &str) -> String {
    channel.trim().trim_start_matches('#').to_lowercase()
}

/// Body of the request: the channel login plus the fields the header shows.
pub fn request_body(channel: &str) -> Value {
    json!({ "query": QUERY, "variables": { "login": login(channel) } })
}

fn title_and_category(value: &Value) -> (String, String) {
    let title = value
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let category = value
        .get("game")
        .and_then(|game| game.get("displayName"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    (title, category)
}

/// Reads `data.user` out of a GraphQL answer.
///
/// A live stream wins; an offline channel falls back to its last broadcast, so
/// the header still shows a title the streamer recognises. `Some` with
/// `live: false` means the answer is known and the channel is off the air.
/// `None` means the answer says nothing about the channel at all (unknown
/// login, null user, error payload), and the header should keep what it already
/// shows.
pub fn parse(payload: &Value) -> Option<StreamInfo> {
    let user = payload
        .get("data")?
        .get("user")
        .filter(|user| !user.is_null())?;
    if let Some(stream) = user.get("stream").filter(|stream| !stream.is_null()) {
        let (title, category) = title_and_category(stream);
        return Some(StreamInfo {
            live: true,
            title,
            category,
        });
    }
    let (title, category) = user
        .get("lastBroadcast")
        .filter(|broadcast| !broadcast.is_null())
        .map(title_and_category)
        .unwrap_or_default();
    Some(StreamInfo {
        live: false,
        title,
        category,
    })
}

/// Fetches the current title and category of one channel.
pub async fn fetch(http: &reqwest::Client, channel: &str) -> Result<StreamInfo> {
    let response = http
        .post(GQL_URL)
        .header("Client-ID", CLIENT_ID)
        .header("User-Agent", concat!("lechat/", env!("CARGO_PKG_VERSION")))
        .json(&request_body(channel))
        .send()
        .await?;
    let status = response.status();
    if !status.is_success() {
        anyhow::bail!("graphql HTTP {status}");
    }
    let payload: Value = response.json().await?;
    if let Some(errors) = payload.get("errors") {
        anyhow::bail!("graphql: {errors}");
    }
    parse(&payload).ok_or_else(|| anyhow::anyhow!("graphql: нет данных о канале {channel}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_drops_the_hash_and_lowercases() {
        assert_eq!(login(" #ETONELEXOT "), "etonelexot");
        assert_eq!(login("try_to_ca7ch"), "try_to_ca7ch");
    }

    #[test]
    fn request_asks_for_the_title_and_the_category() {
        let body = request_body("#etonelexot");
        assert_eq!(body["variables"]["login"], "etonelexot");
        let query = body["query"].as_str().expect("query");
        assert!(query.contains("title"));
        assert!(query.contains("displayName"));
    }

    #[test]
    fn parses_a_live_stream() {
        let payload = json!({
            "data": {
                "user": {
                    "stream": {
                        "title": "Clair Obscur. День 2",
                        "game": { "displayName": "Clair Obscur: Expedition 33" }
                    },
                    "lastBroadcast": {
                        "title": "прошлый стрим",
                        "game": { "displayName": "Art" }
                    }
                }
            }
        });
        let info = parse(&payload).expect("ответ про живой стрим");
        assert!(info.live);
        assert_eq!(
            info.headline(),
            "Clair Obscur. День 2 | Clair Obscur: Expedition 33"
        );
    }

    #[test]
    fn an_offline_channel_falls_back_to_its_last_broadcast() {
        let info = parse(&json!({
            "data": {
                "user": {
                    "stream": null,
                    "lastBroadcast": {
                        "title": "киберпук",
                        "game": { "displayName": "Cyberpunk 2077" }
                    }
                }
            }
        }))
        .expect("ответ про офлайн");
        assert!(!info.live);
        assert_eq!(info.headline(), "киберпук | Cyberpunk 2077");
    }

    #[test]
    fn a_channel_that_never_streamed_has_nothing_to_show() {
        let info = parse(&json!({
            "data": { "user": { "stream": null, "lastBroadcast": null } }
        }))
        .expect("ответ про офлайн");
        assert!(!info.live);
        assert!(info.is_blank());
        assert_eq!(info.headline(), "офлайн");
    }

    #[test]
    fn answers_about_no_channel_are_not_errors() {
        assert!(parse(&json!({ "data": { "user": null } })).is_none());
        assert!(parse(&json!({ "errors": [{ "message": "nope" }] })).is_none());
        assert!(parse(&json!({})).is_none());
    }

    #[test]
    fn a_missing_category_or_title_is_tolerated() {
        let only_title = parse(&json!({
            "data": { "user": { "stream": { "title": "Стрим" } } }
        }))
        .unwrap();
        assert_eq!(only_title.headline(), "Стрим");

        let only_category = parse(&json!({
            "data": { "user": { "stream": { "game": { "displayName": "Art" } } } }
        }))
        .unwrap();
        assert_eq!(only_category.headline(), "Art");
    }

    #[tokio::test]
    #[ignore = "живой запрос к GraphQL Twitch"]
    async fn fetches_a_real_channel() {
        crate::util::install_crypto_provider();
        let http = reqwest::Client::new();
        let info = fetch(&http, "bobross").await.expect("ответ GraphQL");
        assert!(info.live, "канал 24/7 должен быть в эфире");
        assert!(!info.headline().is_empty());
    }
}
