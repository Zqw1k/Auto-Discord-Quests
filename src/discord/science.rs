//! Badge playtime sessions.
//!
//! Discord's desktop client reports running games to `/api/v9/science`. This
//! module reproduces the same three events the client sends for a session
//! (open heartbeat, `launch_game`, closing heartbeat) for games taken from
//! Discord's detection catalog, which is what fills the "games played" badge
//! counters. Nothing here touches the quest flow.

use crate::discord::{api, fingerprint};
use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use rand::seq::SliceRandom;
use rand::Rng;
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT, ACCEPT_LANGUAGE, AUTHORIZATION, CONTENT_TYPE, COOKIE, ORIGIN,
    REFERER, USER_AGENT,
};
use reqwest::Client as HttpClient;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SCIENCE_URL: &str = "https://discord.com/api/v9/science";
const GAMES_URL: &str = "https://cdn.discordapp.com/detectables/games.json";
pub const BATCH_SIZE: usize = 50;
pub const BATCH_DELAY: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Game {
    pub id: String,
    pub name: String,
    pub exe: String,
}

/// Downloaded once per process; the catalog changes rarely and is a few MB.
static CATALOG: Mutex<Option<Vec<Game>>> = Mutex::new(None);
/// Game ids already used in this session, so consecutive runs do not repeat.
static USED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

/// Load Discord's detection catalog, from memory when possible.
pub async fn catalog() -> Result<Vec<Game>> {
    if let Ok(slot) = CATALOG.lock() {
        if let Some(games) = slot.as_ref() {
            return Ok(games.clone());
        }
    }

    let client = HttpClient::builder()
        .user_agent("Mozilla/5.0")
        .timeout(Duration::from_secs(30))
        .build()
        .context("Could not build the game catalog client")?;
    let raw = client
        .get(GAMES_URL)
        .send()
        .await
        .context("Could not download Discord's game catalog")?
        .error_for_status()
        .context("Discord refused to serve the game catalog")?
        .text()
        .await
        .context("Could not read the game catalog")?;

    let games = parse_catalog(&raw)?;
    if games.is_empty() {
        return Err(anyhow!(
            "Discord's game catalog contained no playable entries"
        ));
    }
    if let Ok(mut slot) = CATALOG.lock() {
        *slot = Some(games.clone());
    }
    Ok(games)
}

/// Keep only unique numeric ids that have a Windows executable.
pub fn parse_catalog(raw: &str) -> Result<Vec<Game>> {
    let entries: Vec<Value> =
        serde_json::from_str(raw).context("Discord returned an unexpected game catalog")?;
    let mut seen = HashSet::new();
    let mut games = Vec::new();

    for entry in entries {
        let Some(id) = entry.get("id").and_then(|value| match value {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        }) else {
            continue;
        };
        if id.is_empty() || !id.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        let Some(exe) =
            entry
                .get("executables")
                .and_then(Value::as_array)
                .and_then(|executables| {
                    executables.iter().find_map(|executable| {
                        if executable.get("os").and_then(Value::as_str) != Some("win32") {
                            return None;
                        }
                        executable
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|name| !name.is_empty())
                            .map(str::to_string)
                    })
                })
        else {
            continue;
        };
        if !seen.insert(id.clone()) {
            continue;
        }
        let name = entry
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("Unknown")
            .to_string();
        games.push(Game { id, name, exe });
    }

    Ok(games)
}

/// Pick `count` games, preferring ones this process has not sent yet.
pub fn pick_games(all: &[Game], count: usize) -> Vec<Game> {
    if all.is_empty() {
        return Vec::new();
    }
    let count = count.clamp(1, all.len());
    let mut guard = USED.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let used = guard.get_or_insert_with(HashSet::new);

    let mut picks: Vec<Game> = all
        .iter()
        .filter(|game| !used.contains(&game.id))
        .cloned()
        .collect();
    if picks.len() < count {
        used.clear();
        picks = all.to_vec();
    }
    picks.shuffle(&mut rand::thread_rng());
    picks.truncate(count);
    for game in &picks {
        used.insert(game.id.clone());
    }
    picks
}

/// A fingerprint for the whole run, plus where it came from.
pub struct Fingerprint {
    /// `None` means "synthesize one per game", the fallback.
    pub value: Option<String>,
    pub source: String,
}

/// Prefers a real fingerprint from a signed game installed on this machine,
/// matching Discord's catalog when possible, and falls back to the synthetic
/// layout. Runs on a blocking thread: it scans game folders and signs a file.
pub fn resolve_fingerprint(user_id: &str, exe: &str, games: &[Game]) -> Fingerprint {
    let exe = exe.trim();
    if !exe.is_empty() {
        return match fingerprint::harvest(user_id, Path::new(exe)) {
            Ok(value) => Fingerprint {
                value: Some(value),
                source: exe.to_string(),
            },
            Err(error) => Fingerprint {
                value: None,
                source: format!("{exe}: {error}"),
            },
        };
    }

    let names: HashSet<String> = games
        .iter()
        .map(|game| {
            game.exe
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(&game.exe)
                .to_ascii_lowercase()
        })
        .collect();

    for candidate in fingerprint::installed_game_exes(&names) {
        if let Ok(value) = fingerprint::harvest(user_id, &candidate) {
            return Fingerprint {
                value: Some(value),
                source: candidate.display().to_string(),
            };
        }
    }

    Fingerprint {
        value: None,
        source: "no signed game executable found".to_string(),
    }
}

/// Per-run client identity: fresh ids and super properties, never persisted.
pub struct Session {
    token: String,
    user_id: String,
    cookie: Option<String>,
    analytics_token: String,
    heartbeat_id: String,
    launch_signature: String,
    super_props: String,
    /// Real fingerprint harvested from an installed game, when one is found.
    fingerprint: Option<String>,
}

impl Session {
    pub fn with_fingerprint(
        token: String,
        user_id: String,
        cookie: Option<String>,
        analytics_token: String,
        fingerprint: Option<String>,
    ) -> Self {
        let heartbeat_id = uuid4();
        let launch_signature = uuid4();
        let client_launch_id = uuid4();

        let mut properties = api::super_properties_value();
        if let Some(map) = properties.as_object_mut() {
            map.insert("client_launch_id".into(), json!(client_launch_id));
            map.insert("launch_signature".into(), json!(launch_signature));
            map.insert("client_heartbeat_session_id".into(), json!(heartbeat_id));
            map.insert("client_app_state".into(), json!("focused"));
        }

        Self {
            token,
            user_id,
            cookie,
            analytics_token,
            heartbeat_id,
            launch_signature,
            super_props: BASE64.encode(properties.to_string()),
            fingerprint,
        }
    }
}

/// HTTP client for `/science`. It differs from the REST client because the
/// super properties carry the session ids and the cookie is optional.
pub struct Poster {
    http: HttpClient,
    analytics_token: String,
}

impl Poster {
    pub fn new(session: &Session) -> Result<Self> {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static("*/*"));
        headers.insert(ACCEPT_LANGUAGE, HeaderValue::from_static("en-US,en;q=0.9"));
        headers.insert(
            AUTHORIZATION,
            HeaderValue::from_str(&session.token).context("Token contains invalid characters")?,
        );
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(cookie) = session.cookie.as_deref().filter(|value| !value.is_empty()) {
            headers.insert(
                COOKIE,
                HeaderValue::from_str(cookie).context("Cookie contains invalid characters")?,
            );
        }
        headers.insert(ORIGIN, HeaderValue::from_static("https://discord.com"));
        headers.insert(
            REFERER,
            HeaderValue::from_static("https://discord.com/channels/@me"),
        );
        headers.insert(
            USER_AGENT,
            HeaderValue::from_str(&api::user_agent()).context("Could not build User-Agent")?,
        );
        headers.insert(
            "x-debug-options",
            HeaderValue::from_static("bugReporterEnabled"),
        );
        headers.insert("x-discord-locale", HeaderValue::from_static("en-US"));
        headers.insert(
            "x-super-properties",
            HeaderValue::from_str(&session.super_props)
                .context("Could not build x-super-properties")?,
        );

        let http = HttpClient::builder()
            .default_headers(headers)
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .context("Could not build the science client")?;

        Ok(Self {
            http,
            analytics_token: session.analytics_token.clone(),
        })
    }

    /// Returns the HTTP status and, on failure, Discord's response body.
    /// Status `0` means the request never reached Discord.
    pub async fn post(&self, events: &[Value]) -> (u16, String) {
        let payload = json!({ "token": self.analytics_token, "events": events });
        let response = match self.http.post(SCIENCE_URL).json(&payload).send().await {
            Ok(response) => response,
            Err(error) => return (0, format!("Could not reach Discord: {error}")),
        };
        let status = response.status().as_u16();
        if response.status().is_success() {
            return (status, String::new());
        }
        let body = response.text().await.unwrap_or_default();
        (status, body.chars().take(180).collect())
    }
}

/// Builds the event stream, keeping one running sequence number like the
/// real client does for the whole session.
pub struct EventBuilder<'a> {
    session: &'a Session,
    sequence: u64,
}

impl<'a> EventBuilder<'a> {
    pub fn new(session: &'a Session) -> Self {
        Self {
            session,
            sequence: 0,
        }
    }

    fn next_sequence(&mut self) -> u64 {
        self.sequence += 1;
        self.sequence
    }

    /// One session: open heartbeat (`0 ms`), `launch_game`, closing heartbeat.
    pub fn events_for(&mut self, game: &Game, duration_ms: u64) -> Vec<Value> {
        let now = now_ms();
        let start = now.saturating_sub(duration_ms);
        let game_session_id = uuid4();

        let opening = self.heartbeat(game, 0, &game_session_id, true, false, start);
        let launch = self.launch(game, now);
        let closing = self.heartbeat(game, duration_ms, &game_session_id, false, true, now);
        vec![opening, launch, closing]
    }

    fn launch(&mut self, game: &Game, now: u64) -> Value {
        let executable_fingerprint = match self.session.fingerprint.as_deref() {
            Some(value) => value.to_string(),
            None => fingerprint::synthesize_fingerprint(
                &self.session.user_id,
                &game.id,
                &game.exe,
                true,
            ),
        };
        let sequence = self.next_sequence();

        json!({
            "type": "launch_game",
            "properties": {
                "client_track_timestamp": now,
                "client_heartbeat_session_id": self.session.heartbeat_id,
                "event_sequence_number": sequence,
                "game": game.name,
                "game_id": game.id,
                "verified": true,
                "elevated": false,
                "is_launcher": false,
                "game_platform": "desktop",
                "detection_method": "verified_game",
                "is_overlay_enabled": false,
                "is_overlay_game_enabled": true,
                "is_overlay_game_source": "OOP_DEFAULT_DATABASE",
                "fullscreen_type": "UNKNOWN",
                "hardware_display_count": 1,
                "overlay_method": "Disabled",
                "activity_status_enabled": true,
                "activity_status_shared_guilds": [],
                "current_user_status": "online",
                "game_detection_enabled": true,
                "executable_path": game.exe,
                "voice_channel_id": Value::Null,
                "voice_channel_type": Value::Null,
                "voice_channel_bitrate": Value::Null,
                "voice_channel_guild_id": Value::Null,
                "hidden_by_distributor": false,
                "game_metadata": Value::Null,
                "executable_fingerprint": executable_fingerprint,
                "client_performance_cpu": Value::Null,
                "client_performance_memory": Value::Null,
                "cpu_core_count": Value::Null,
                "accessibility_features": 0,
                "rendered_locale": "en-US",
                "launch_signature": self.session.launch_signature,
                "client_rtc_state": Value::Null,
                "client_app_state": "focused",
                "client_send_timestamp": now,
            }
        })
    }

    fn heartbeat(
        &mut self,
        game: &Game,
        duration_ms: u64,
        game_session_id: &str,
        initial: bool,
        final_heartbeat: bool,
        timestamp: u64,
    ) -> Value {
        let sequence = self.next_sequence();
        json!({
            "type": "running_game_heartbeat",
            "properties": {
                "client_track_timestamp": timestamp,
                "client_heartbeat_session_id": self.session.heartbeat_id,
                "event_sequence_number": sequence,
                "game_id": game.id,
                "game_name": game.name,
                "game_metadata": Value::Null,
                "game_executable": game.exe,
                "game_detection_enabled": true,
                "initial_heartbeat": initial,
                "final_heartbeat": final_heartbeat,
                "game_session_id": game_session_id,
                "duration_tracked_ms": duration_ms,
                "rtc_connection_id": Value::Null,
                "media_session_id": Value::Null,
                "launch_signature": self.session.launch_signature,
                "client_app_state": "focused",
                "client_send_timestamp": timestamp,
            }
        })
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn uuid4() -> String {
    let mut bytes: [u8; 16] = rand::thread_rng().gen();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

#[cfg(debug_assertions)]
/// Debug-only live check: send one batch with the real endpoint and report the
/// HTTP status. The token is read from stdin by `--science-probe`.
pub async fn probe(
    token: &str,
    count: usize,
    hours: f64,
    cookie: Option<String>,
) -> Result<String> {
    let api = crate::discord::DiscordApi::new(token)?;
    let user = api.get_me().await?;
    println!("account: {}", user.handle());

    let analytics_token = api.analytics_token().await?;
    println!("analytics token: {} chars", analytics_token.len());

    let all_games = catalog().await?;
    println!("catalog: {} games", all_games.len());

    let games = pick_games(&all_games, count.clamp(1, 50));
    let duration_ms = (hours.clamp(0.0, 24.0) * 3_600_000.0).round() as u64;
    let fingerprint = resolve_fingerprint(&user.id, "", &all_games);
    match &fingerprint.value {
        Some(_) => println!("fingerprint: real, {}", fingerprint.source),
        None => println!("fingerprint: synthetic ({})", fingerprint.source),
    }
    let session = Session::with_fingerprint(
        token.to_string(),
        user.id,
        cookie,
        analytics_token,
        fingerprint.value,
    );
    let poster = Poster::new(&session)?;
    let mut builder = EventBuilder::new(&session);

    let mut events = Vec::with_capacity(games.len() * 3);
    for game in &games {
        events.extend(builder.events_for(game, duration_ms));
        println!(
            "  session: {} ({}) for {} ms",
            game.name, game.exe, duration_ms
        );
    }

    println!("posting {} events…", events.len());
    let (status, body) = poster.post(&events).await;
    if (200..300).contains(&status) {
        println!("accepted: HTTP {status}");
        Ok(format!("{} events accepted", events.len()))
    } else {
        println!("rejected: HTTP {status} {body}");
        Err(anyhow!("science rejected the batch (HTTP {status})"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn game(id: &str, name: &str) -> Game {
        Game {
            id: id.into(),
            name: name.into(),
            exe: format!("{name}.exe"),
        }
    }

    #[test]
    fn catalog_keeps_only_windows_entries_with_numeric_ids() {
        let raw = r#"[
            {"id":"1","name":"Alpha","executables":[{"os":"win32","name":"alpha.exe"}]},
            {"id":"1","name":"Duplicate","executables":[{"os":"win32","name":"alpha.exe"}]},
            {"id":"2","name":"Mac Only","executables":[{"os":"darwin","name":"mac"}]},
            {"id":"abc","name":"Bad id","executables":[{"os":"win32","name":"bad.exe"}]},
            {"id":"3","name":"Beta","executables":[{"os":"win32","name":"  "},{"os":"linux","name":"beta"},{"os":"win32","name":"beta.exe"}]}
        ]"#;
        let games = parse_catalog(raw).unwrap();
        assert_eq!(games.len(), 2);
        assert_eq!(games[0].id, "1");
        assert_eq!(games[0].name, "Alpha");
        assert_eq!(games[0].exe, "alpha.exe");
        assert_eq!(games[1].exe, "beta.exe");
    }

    #[test]
    fn uuid_is_version_four() {
        let id = uuid4();
        assert_eq!(id.len(), 36);
        let parts: Vec<&str> = id.split('-').collect();
        assert_eq!(
            parts.iter().map(|part| part.len()).collect::<Vec<_>>(),
            vec![8, 4, 4, 4, 12]
        );
        assert_eq!(&id[14..15], "4");
        assert!(matches!(&id[19..20], "8" | "9" | "a" | "b"));
    }

    #[test]
    fn a_session_is_three_ordered_events() {
        let session =
            Session::with_fingerprint("token".into(), "42".into(), None, "analytics".into(), None);
        let mut builder = EventBuilder::new(&session);
        let events = builder.events_for(&game("99", "Cool Game"), 7_200_000);

        assert_eq!(events.len(), 3);
        assert_eq!(events[0]["type"], "running_game_heartbeat");
        assert_eq!(events[1]["type"], "launch_game");
        assert_eq!(events[2]["type"], "running_game_heartbeat");

        let opening = &events[0]["properties"];
        let launch = &events[1]["properties"];
        let closing = &events[2]["properties"];
        assert_eq!(opening["initial_heartbeat"], true);
        assert_eq!(opening["final_heartbeat"], false);
        assert_eq!(opening["duration_tracked_ms"], 0);
        assert_eq!(closing["initial_heartbeat"], false);
        assert_eq!(closing["final_heartbeat"], true);
        assert_eq!(closing["duration_tracked_ms"], 7_200_000);
        assert_eq!(opening["game_session_id"], closing["game_session_id"]);
        assert_eq!(launch["game_id"], "99");
        assert_eq!(
            launch["executable_fingerprint"].as_str().unwrap().len(),
            196
        );
        assert_eq!(opening["event_sequence_number"], 1);
        assert_eq!(launch["event_sequence_number"], 2);
        assert_eq!(closing["event_sequence_number"], 3);
        assert!(closing["client_track_timestamp"].as_u64().unwrap() >= 7_200_000);
    }

    #[test]
    fn picks_do_not_repeat_until_the_catalog_is_exhausted() {
        let games: Vec<Game> = (0..6)
            .map(|index| game(&index.to_string(), &format!("Game {index}")))
            .collect();
        // The used list is process-wide; drain it first so the assertion is stable.
        let _ = pick_games(&games, games.len());

        let first = pick_games(&games, 2);
        let second = pick_games(&games, 2);
        assert_eq!(first.len(), 2);
        assert_eq!(second.len(), 2);
        for pick in &first {
            assert!(!second.iter().any(|other| other.id == pick.id));
        }
    }
}
