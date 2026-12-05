//! The on-disk session store: one JSON file per session plus an `index.json`
//! summary. Port of `internal/session`.
//!
//! Index mutations are read-modify-write with an atomic rename and no
//! cross-process lock: this assumes a single interactive CLI per sessions
//! directory. Session files themselves are never affected by a lost index
//! update.

use crate::gofmt::quote;
use crate::gojson;
use crate::paths::{self, read_file};
use crate::timestamp::Timestamp;
use neo_base::atomicfile::{self, GoIoError};
use neo_base::Ctx;
use neo_llm::{null_as_default, Message, Role, Usage};
use serde::{Deserialize, Serialize, Serializer};
use std::fs;
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

const INDEX_FILE: &str = "index.json";

/// `Display` is the complete user-facing message.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// No session file with that id (Go: `session.ErrNotFound`).
    #[error("session not found")]
    NotFound,
    /// The id is blank or contains a path separator.
    #[error("invalid session id {}", quote(.0))]
    InvalidId(String),
    #[error("search query is empty")]
    EmptyQuery,
    /// `$HOME` is unset, so there is no default sessions directory.
    #[error("home dir: {0}")]
    HomeDir(String),
    #[error("read session {id}: {source}")]
    Read { id: String, source: GoIoError },
    #[error("parse session {id}: {source}")]
    Parse {
        id: String,
        source: serde_json::Error,
    },
    #[error("encode session {id}: {source}")]
    Encode {
        id: String,
        source: serde_json::Error,
    },
    #[error("read session index: {0}")]
    ReadIndex(GoIoError),
    #[error("parse session index: {0}")]
    ParseIndex(serde_json::Error),
    #[error("encode session index: {0}")]
    EncodeIndex(serde_json::Error),
    #[error("create sessions dir: {0}")]
    CreateDir(GoIoError),
    #[error("generate session id: {0}")]
    GenerateId(GoIoError),
    #[error("{0}")]
    Write(#[from] atomicfile::Error),
    /// The caller's context ended during a search.
    #[error("{0}")]
    Context(#[from] neo_base::CtxError),
}

impl Error {
    /// Whether this is [`Error::NotFound`].
    pub fn is_not_found(&self) -> bool {
        matches!(self, Error::NotFound)
    }
}

/// Session summary, stored in the session file and in the index.
///
/// Field names, order and omit-when-empty rules match the Go struct tags.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Metadata {
    #[serde(default, deserialize_with = "null_as_default")]
    pub id: String,
    #[serde(
        default,
        deserialize_with = "null_as_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub title: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub cwd: String,
    #[serde(default, deserialize_with = "null_as_default")]
    pub model: String,
    /// Which LLM backend produced the transcript.
    #[serde(
        default,
        deserialize_with = "null_as_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub provider: String,
    /// Distinguishes the OpenAI API-key and subscription adapters.
    #[serde(
        default,
        deserialize_with = "null_as_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub openai_auth: String,
    /// The agent profile whose prompt replaced the built-in one; empty for
    /// the built-in coding prompt.
    #[serde(
        default,
        deserialize_with = "null_as_default",
        skip_serializing_if = "String::is_empty"
    )]
    pub agent: String,
    #[serde(default)]
    pub created_at: Timestamp,
    #[serde(default)]
    pub updated_at: Timestamp,
}

/// A saved conversation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Session {
    #[serde(default, deserialize_with = "null_as_default")]
    pub metadata: Metadata,
    /// Written as `null` while empty (a Go nil slice); `null` reads as empty.
    #[serde(
        default,
        deserialize_with = "null_as_default",
        serialize_with = "empty_as_null"
    )]
    pub messages: Vec<Message>,
    #[serde(default, deserialize_with = "null_as_default")]
    pub usage: Usage,
}

fn empty_as_null<S: Serializer, T: Serialize>(
    items: &[T],
    serializer: S,
) -> Result<S::Ok, S::Error> {
    if items.is_empty() {
        serializer.serialize_none()
    } else {
        items.serialize(serializer)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    pub metadata: Metadata,
    /// The match with up to 48 characters of context either side, whitespace
    /// collapsed, `...` where the transcript was cut.
    pub excerpt: String,
}

/// A session that could not be searched.
#[derive(Debug)]
pub struct SearchWarning {
    pub id: String,
    pub err: Error,
}

/// What a search found, newest session first, plus the sessions it skipped.
#[derive(Debug, Default)]
pub struct SearchOutcome {
    pub results: Vec<SearchResult>,
    pub warnings: Vec<SearchWarning>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Index {
    #[serde(
        default,
        deserialize_with = "null_as_default",
        serialize_with = "empty_as_null"
    )]
    sessions: Vec<Metadata>,
}

/// `$HOME/.neo/sessions`.
pub fn default_dir() -> Result<PathBuf, Error> {
    match paths::home_dir() {
        Some(home) => Ok(home.join(".neo").join("sessions")),
        None => Err(Error::HomeDir(paths::HOME_NOT_DEFINED.to_string())),
    }
}

/// Persists sessions under one directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// The store at [`default_dir`]. Nothing is created until the first save.
    pub fn default_store() -> Result<Store, Error> {
        Ok(Store::new(default_dir()?))
    }

    pub fn new(dir: impl Into<PathBuf>) -> Store {
        Store { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Create and save a session. A missing id is generated; missing
    /// timestamps are set to now.
    pub fn create(&self, mut metadata: Metadata) -> Result<Session, Error> {
        let now = Timestamp::now();
        if metadata.id.is_empty() {
            metadata.id = new_id()?;
        }
        if metadata.created_at.is_zero() {
            metadata.created_at = now;
        }
        if metadata.updated_at.is_zero() {
            metadata.updated_at = metadata.created_at;
        }
        let mut session = Session {
            metadata,
            ..Session::default()
        };
        self.save(&mut session)?;
        Ok(session)
    }

    /// Load one session by id.
    pub fn load(&self, id: &str) -> Result<Session, Error> {
        let id = id.trim();
        if id.is_empty() || has_path_separator(id) {
            return Err(Error::InvalidId(id.to_string()));
        }
        let bytes = match read_file(&self.session_path(id)) {
            Ok(bytes) => bytes,
            Err(err) if paths::is_not_exist(&err) => return Err(Error::NotFound),
            Err(source) => {
                return Err(Error::Read {
                    id: id.to_string(),
                    source,
                })
            }
        };
        let mut session: Session =
            serde_json::from_slice(&bytes).map_err(|source| Error::Parse {
                id: id.to_string(),
                source,
            })?;
        if session.metadata.id.is_empty() {
            session.metadata.id = id.to_string();
        }
        Ok(session)
    }

    /// Write the session file and update the index. Sets `updated_at` to now
    /// and fills in a missing id, `created_at` and title on `session`.
    pub fn save(&self, session: &mut Session) -> Result<(), Error> {
        if session.metadata.id.trim().is_empty() {
            session.metadata.id = new_id()?;
        }
        if has_path_separator(&session.metadata.id) {
            return Err(Error::InvalidId(session.metadata.id.clone()));
        }
        let now = Timestamp::now();
        if session.metadata.created_at.is_zero() {
            session.metadata.created_at = now;
        }
        session.metadata.updated_at = now;
        if session.metadata.title.is_empty() {
            session.metadata.title = title_from_messages(&session.messages);
        }
        self.create_dir()?;
        let bytes = gojson::to_vec_indent(session).map_err(|source| Error::Encode {
            id: session.metadata.id.clone(),
            source,
        })?;
        write_json_atomic(&self.session_path(&session.metadata.id), bytes)?;

        let mut index = self.read_index()?;
        match index
            .sessions
            .iter_mut()
            .find(|m| m.id == session.metadata.id)
        {
            Some(existing) => *existing = session.metadata.clone(),
            None => index.sessions.push(session.metadata.clone()),
        }
        self.write_index(&index)
    }

    /// Every indexed session, most recently updated first. Reads only the
    /// index; a missing store is an empty list.
    pub fn list(&self) -> Result<Vec<Metadata>, Error> {
        let mut items = self.read_index()?.sessions;
        items.sort_by_key(|item| std::cmp::Reverse(item.updated_at));
        Ok(items)
    }

    /// Case-insensitive substring search over every indexed session's
    /// transcript, newest first. Sessions that cannot be loaded become
    /// warnings rather than failing the search.
    pub fn search(&self, ctx: &Ctx, query: &str) -> Result<SearchOutcome, Error> {
        let query = query.trim();
        if query.is_empty() {
            return Err(Error::EmptyQuery);
        }
        let needle = go_to_lower(query);
        let mut outcome = SearchOutcome::default();
        for metadata in self.list()? {
            if let Some(err) = ctx.err() {
                return Err(Error::Context(err));
            }
            let session = match self.load(&metadata.id) {
                Ok(session) => session,
                Err(err) => {
                    outcome.warnings.push(SearchWarning {
                        id: metadata.id,
                        err,
                    });
                    continue;
                }
            };
            let text = transcript_text(&session.messages);
            if let Some(index) = go_to_lower(&text).find(&needle) {
                outcome.results.push(SearchResult {
                    metadata: session.metadata,
                    excerpt: matching_excerpt(&text, index, query.len()),
                });
            }
        }
        Ok(outcome)
    }

    fn session_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn index_path(&self) -> PathBuf {
        self.dir.join(INDEX_FILE)
    }

    fn create_dir(&self) -> Result<(), Error> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(&self.dir)
            .map_err(|e| Error::CreateDir(GoIoError::new("mkdir", &self.dir, e)))
    }

    fn read_index(&self) -> Result<Index, Error> {
        match read_file(&self.index_path()) {
            Ok(bytes) => serde_json::from_slice::<Option<Index>>(&bytes)
                .map(Option::unwrap_or_default)
                .map_err(Error::ParseIndex),
            Err(err) if paths::is_not_exist(&err) => Ok(Index::default()),
            Err(err) => Err(Error::ReadIndex(err)),
        }
    }

    fn write_index(&self, index: &Index) -> Result<(), Error> {
        self.create_dir()?;
        let bytes = gojson::to_vec_indent(index).map_err(Error::EncodeIndex)?;
        write_json_atomic(&self.index_path(), bytes)
    }
}

/// Sessions hold full transcripts (potentially sensitive file contents), so
/// they are written 0600 like the auth store.
fn write_json_atomic(path: &Path, mut bytes: Vec<u8>) -> Result<(), Error> {
    bytes.push(b'\n');
    atomicfile::write(path, &bytes, 0o600, 0o755)?;
    Ok(())
}

/// The session title: the first user message's visible text, flattened to one
/// line of at most 80 characters. Empty when there is none.
pub fn title_from_messages(messages: &[Message]) -> String {
    for message in messages {
        if message.role != Role::User {
            continue;
        }
        if !message.display_text.trim().is_empty() {
            return title_from_text(&message.display_text);
        }
        for block in &message.content {
            if block.kind == "text" && !block.text.trim().is_empty() {
                return title_from_text(&block.text);
            }
        }
    }
    String::new()
}

/// Collapse whitespace and cut to 80 characters, ending in `…` when cut.
pub fn title_from_text(text: &str) -> String {
    const MAX: usize = 80;
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.chars().count() <= MAX {
        return text;
    }
    let cut: String = text.chars().take(MAX - 1).collect();
    format!("{}…", cut.trim())
}

/// The searchable text of a transcript: message texts and tool results joined
/// with newlines. A user message with display text contributes that instead
/// of its (expanded) text blocks.
fn transcript_text(messages: &[Message]) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for message in messages {
        let shown = message.role == Role::User && !message.display_text.trim().is_empty();
        if shown {
            parts.push(&message.display_text);
        }
        for block in &message.content {
            match block.kind.as_str() {
                "text" if !shown => parts.push(&block.text),
                "tool_result" => parts.push(&block.content),
                _ => {}
            }
        }
    }
    parts.join("\n")
}

/// Go's `strings.ToLower`: each character maps to its simple lower-case form,
/// with none of the context-sensitive or multi-character special cases.
fn go_to_lower(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c == '\u{130}' {
                return 'i';
            }
            let mut lower = c.to_lowercase();
            match (lower.next(), lower.next()) {
                (Some(l), None) => l,
                _ => c,
            }
        })
        .collect()
}

/// The match at byte `index` (found in the lower-cased text) of `query_len`
/// bytes, with 48 characters of context either side.
///
/// Like Go, the index is applied to the original text. Lower-casing can
/// change a character's encoded length, in which case the window drifts; Go
/// would additionally panic if it drifted past the end, which is clamped
/// here.
fn matching_excerpt(text: &str, index: usize, query_len: usize) -> String {
    const CONTEXT_RUNES: usize = 48;
    let chars: Vec<char> = text.chars().collect();
    let index = index.min(text.len());
    let byte_to_rune = text.char_indices().take_while(|(i, _)| *i < index).count();
    let query_end = index.saturating_add(query_len).min(text.len());
    let query_runes = go_rune_count(&text.as_bytes()[index..query_end]);
    let start = byte_to_rune.saturating_sub(CONTEXT_RUNES);
    let end = chars.len().min(byte_to_rune + query_runes + CONTEXT_RUNES);
    let window: String = chars[start.min(end)..end].iter().collect();
    let mut excerpt = window.split_whitespace().collect::<Vec<_>>().join(" ");
    if start > 0 {
        excerpt.insert_str(0, "...");
    }
    if end < chars.len() {
        excerpt.push_str("...");
    }
    excerpt
}

/// `len([]rune(string(bytes)))`: every invalid byte counts as one rune.
fn go_rune_count(bytes: &[u8]) -> usize {
    let mut count = 0;
    let mut i = 0;
    while i < bytes.len() {
        let width = match bytes[i] {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => 1,
        };
        let valid = bytes
            .get(i..i + width)
            .is_some_and(|chunk| std::str::from_utf8(chunk).is_ok());
        i += if valid { width } else { 1 };
        count += 1;
    }
    count
}

fn has_path_separator(id: &str) -> bool {
    id.contains(['/', '\\'])
}

/// `sess_` plus 16 hex characters from the operating system's random source.
fn new_id() -> Result<String, Error> {
    const SOURCE: &str = "/dev/urandom";
    let mut bytes = [0u8; 8];
    fs::File::open(SOURCE)
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| Error::GenerateId(GoIoError::new("read", SOURCE, e)))?;
    let mut id = String::from("sess_");
    for b in bytes {
        id.push_str(&format!("{b:02x}"));
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo_llm::ContentBlock;
    use serde_json::{json, Value};
    use std::os::unix::fs::PermissionsExt;
    use tempfile::TempDir;

    fn store() -> (TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().join("sessions"));
        (dir, store)
    }

    fn user(text: &str) -> Message {
        Message::user_text(text)
    }

    fn save_search_session(store: &Store, id: &str, title: &str, text: &str) {
        let mut session = Session {
            metadata: Metadata {
                id: id.into(),
                cwd: "/repo".into(),
                model: "test".into(),
                title: title.into(),
                ..Metadata::default()
            },
            messages: vec![user(text)],
            usage: Usage::default(),
        };
        store.save(&mut session).unwrap();
    }

    /// Write session files and an index the way the conformance suite seeds
    /// a store: plain JSON, not produced by this code.
    fn seed(store: &Store, sessions: &[Value]) {
        fs::create_dir_all(store.dir()).unwrap();
        for session in sessions {
            let id = session["metadata"]["id"].as_str().unwrap();
            fs::write(
                store.dir().join(format!("{id}.json")),
                serde_json::to_string_pretty(session).unwrap(),
            )
            .unwrap();
        }
        let index =
            json!({"sessions": sessions.iter().map(|s| s["metadata"].clone()).collect::<Vec<_>>()});
        fs::write(
            store.dir().join("index.json"),
            serde_json::to_string_pretty(&index).unwrap(),
        )
        .unwrap();
    }

    fn seeded(id: &str, title: &str, updated: &str, messages: Value) -> Value {
        json!({
            "metadata": {"id": id, "title": title, "cwd": "/srv/project", "model": "claude-opus-5",
                         "provider": "anthropic", "created_at": "2026-01-01T00:00:00Z", "updated_at": updated},
            "messages": messages,
            "usage": {"input_tokens": 0, "output_tokens": 0, "cache_creation_tokens": 0, "cache_read_tokens": 0},
        })
    }

    fn text(role: &str, s: &str) -> Value {
        json!({"role": role, "content": [{"type": "text", "text": s}]})
    }

    // Go: TestStoreCreateSaveLoadList
    #[test]
    fn create_save_load_list() {
        let (_dir, store) = store();
        let mut session = store
            .create(Metadata {
                cwd: "/repo".into(),
                model: "test-model".into(),
                ..Metadata::default()
            })
            .unwrap();
        let id = session.metadata.id.clone();
        assert_eq!(id.len(), 21);
        assert!(id.starts_with("sess_"));
        assert!(
            id[5..].chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')),
            "{id}"
        );
        // Saving stamps updated_at, so it is at or just after created_at.
        assert!(session.metadata.updated_at >= session.metadata.created_at);
        assert!(!session.metadata.created_at.is_zero());

        session.messages = vec![user("  summarize this repository\nplease  ")];
        store.save(&mut session).unwrap();

        let loaded = store.load(&id).unwrap();
        assert_eq!(loaded.metadata.title, "summarize this repository please");
        assert_eq!(
            loaded.messages[0].content[0].text,
            "  summarize this repository\nplease  "
        );
        assert_eq!(loaded, session);

        session.usage = Usage {
            input_tokens: 1,
            output_tokens: 2,
            cache_creation_tokens: 3,
            cache_read_tokens: 4,
        };
        store.save(&mut session).unwrap();
        assert_eq!(store.load(&id).unwrap().usage, session.usage);
        // Surrounding whitespace in the id is ignored when loading.
        assert_eq!(store.load(&format!(" {id}\n")).unwrap().metadata.id, id);

        let raw: Value =
            serde_json::from_slice(&fs::read(store.session_path(&id)).unwrap()).unwrap();
        for key in [
            "input_tokens",
            "output_tokens",
            "cache_creation_tokens",
            "cache_read_tokens",
        ] {
            assert!(raw["usage"].get(key).is_some(), "usage missing {key}");
        }

        let items = store.list().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0], session.metadata);
    }

    /// The exact bytes of a new session and its index: Go's field order,
    /// omitted empty fields, `null` messages, two-space indent, trailing
    /// newline, private mode.
    #[test]
    fn file_format_matches_go() {
        let (_dir, store) = store();
        let created = Timestamp::parse("2026-12-05T13:10:04.665192731Z").unwrap();
        let session = store
            .create(Metadata {
                id: "sess_0123456789abcdef".into(),
                cwd: "/repo".into(),
                model: "claude-opus-5".into(),
                provider: "anthropic".into(),
                created_at: created,
                ..Metadata::default()
            })
            .unwrap();
        let updated = session.metadata.updated_at.to_string();
        assert!(updated.ends_with('Z'), "{updated}");
        let path = store.dir().join("sess_0123456789abcdef.json");
        let metadata = format!(
            "\"id\": \"sess_0123456789abcdef\",\n@\"cwd\": \"/repo\",\n@\"model\": \"claude-opus-5\",\n@\"provider\": \"anthropic\",\n@\"created_at\": \"2026-12-05T13:10:04.665192731Z\",\n@\"updated_at\": \"{updated}\"\n"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!(
                "{{\n  \"metadata\": {{\n    {}  }},\n  \"messages\": null,\n  \"usage\": {{\n    \"input_tokens\": 0,\n    \"output_tokens\": 0,\n    \"cache_creation_tokens\": 0,\n    \"cache_read_tokens\": 0\n  }}\n}}\n",
                metadata.replace('@', "    ")
            )
        );
        assert_eq!(
            fs::read_to_string(store.dir().join("index.json")).unwrap(),
            format!(
                "{{\n  \"sessions\": [\n    {{\n      {}    }}\n  ]\n}}\n",
                metadata.replace('@', "      ")
            )
        );
        for file in [path, store.dir().join("index.json")] {
            assert_eq!(
                fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(
            fs::metadata(store.dir()).unwrap().permissions().mode() & 0o777,
            0o755
        );
        // A session with no messages loads back with none.
        assert!(store
            .load("sess_0123456789abcdef")
            .unwrap()
            .messages
            .is_empty());
    }

    #[test]
    fn optional_metadata_and_transcript_blocks_round_trip() {
        let (_dir, store) = store();
        let mut input = neo_llm::Input::new();
        input.insert("command".into(), json!("echo '<a> & b'"));
        let mut session = Session {
            metadata: Metadata {
                id: "sess_full".into(),
                title: "Given title".into(),
                cwd: "/repo".into(),
                model: "gpt-6.1-sol".into(),
                provider: "openai".into(),
                openai_auth: "subscription".into(),
                agent: "reviewer".into(),
                ..Metadata::default()
            },
            messages: vec![
                Message {
                    role: Role::User,
                    content: vec![ContentBlock::text("[skill: plan]\nbody")],
                    display_text: "/plan it".into(),
                },
                Message::new(
                    Role::Assistant,
                    vec![ContentBlock::tool_use("t1", "bash", input)],
                ),
                Message::new(
                    Role::User,
                    vec![ContentBlock::tool_result("t1", "out", true)],
                ),
            ],
            usage: Usage::default(),
        };
        store.save(&mut session).unwrap();
        assert_eq!(session.metadata.title, "Given title");

        let bytes = fs::read_to_string(store.session_path("sess_full")).unwrap();
        let raw: Value = serde_json::from_str(&bytes).unwrap();
        // serde_json's map is sorted, so key order is checked on the text.
        let position = |key: &str| bytes.find(&format!("\"{key}\"")).unwrap();
        let order = [
            "id",
            "title",
            "cwd",
            "model",
            "provider",
            "openai_auth",
            "agent",
            "created_at",
            "updated_at",
        ];
        assert!(order.windows(2).all(|w| position(w[0]) < position(w[1])));
        assert_eq!(raw["messages"][0]["display_text"], "/plan it");
        // Go's encoder escapes <, > and & inside strings.
        let bs = '\\';
        assert!(
            bytes.contains(&format!("echo '{bs}u003ca{bs}u003e {bs}u0026 b'")),
            "{bytes}"
        );
        assert_eq!(store.load("sess_full").unwrap(), session);
    }

    // Go: TestVisibleMessageTextDrivesTitleAndSearchText
    #[test]
    fn visible_message_text_drives_title_and_search_text() {
        let messages = vec![Message {
            role: Role::User,
            display_text: "/review internal/auth".into(),
            content: vec![
                ContentBlock::text("[phase: review]\nprivate prompt body"),
                ContentBlock::tool_result("t", "tool output", false),
            ],
        }];
        assert_eq!(title_from_messages(&messages), "/review internal/auth");
        assert_eq!(
            transcript_text(&messages),
            "/review internal/auth\ntool output"
        );

        let messages = vec![
            Message::new(Role::Assistant, vec![ContentBlock::text("assistant first")]),
            Message::new(
                Role::User,
                vec![ContentBlock::tool_result("t", "result", false)],
            ),
            Message::new(
                Role::User,
                vec![
                    ContentBlock::text("  "),
                    ContentBlock::text("real question"),
                ],
            ),
        ];
        assert_eq!(title_from_messages(&messages), "real question");
        assert_eq!(
            transcript_text(&messages),
            "assistant first\nresult\n  \nreal question"
        );
        assert_eq!(title_from_messages(&[]), "");
    }

    // Go: TestStoreLoadOlderSessionWithoutUsage
    #[test]
    fn load_older_session_without_usage() {
        let (_dir, store) = store();
        fs::create_dir_all(store.dir()).unwrap();
        let body = r#"{
  "metadata": {
    "id": "sess_old",
    "source": "tui",
    "cwd": "/repo",
    "model": "test",
    "created_at": "2026-01-01T00:00:00Z",
    "updated_at": "2026-01-01T00:00:00Z"
  },
  "messages": [
    {"role": "user", "content": [{"type": "text", "text": "hello"}]}
  ]
}"#;
        fs::write(store.session_path("sess_old"), body).unwrap();
        let loaded = store.load("sess_old").unwrap();
        assert_eq!(loaded.usage, Usage::default());
        assert_eq!(loaded.messages[0].content[0].text, "hello");
        assert_eq!(
            loaded.metadata.created_at.to_string(),
            "2026-01-01T00:00:00Z"
        );
    }

    #[test]
    fn load_tolerates_nulls_and_missing_fields() {
        let (_dir, store) = store();
        fs::create_dir_all(store.dir()).unwrap();
        fs::write(
            store.session_path("a"),
            r#"{"metadata":{"cwd":null},"messages":null,"usage":null}"#,
        )
        .unwrap();
        let loaded = store.load("a").unwrap();
        // The id falls back to the file's id.
        assert_eq!(loaded.metadata.id, "a");
        assert!(loaded.messages.is_empty());
        assert!(loaded.metadata.created_at.is_zero());
        fs::write(store.session_path("b"), "{}").unwrap();
        assert_eq!(store.load("b").unwrap().metadata.id, "b");
    }

    #[test]
    fn load_errors() {
        let (_dir, store) = store();
        assert!(store.load("sess_missing").unwrap_err().is_not_found());
        assert_eq!(
            store.load("sess_missing").unwrap_err().to_string(),
            "session not found"
        );
        for (id, shown) in [
            ("", ""),
            ("  ", ""),
            ("a/b", "a/b"),
            (" ../x ", "../x"),
            ("a\\b", "a\\\\b"),
        ] {
            let err = store.load(id).unwrap_err();
            assert!(matches!(err, Error::InvalidId(_)));
            assert_eq!(err.to_string(), format!("invalid session id \"{shown}\""));
        }
        fs::create_dir_all(store.dir()).unwrap();
        fs::write(store.session_path("sess_bad"), "{broken").unwrap();
        let message = store.load("sess_bad").unwrap_err().to_string();
        assert!(message.starts_with("parse session sess_bad: "), "{message}");
        fs::create_dir(store.session_path("sess_dir")).unwrap();
        assert_eq!(
            store.load("sess_dir").unwrap_err().to_string(),
            format!(
                "read session sess_dir: read {}: is a directory",
                store.session_path("sess_dir").display()
            )
        );
    }

    #[test]
    fn save_validates_and_generates_ids() {
        let (_dir, store) = store();
        let mut bad = Session::default();
        bad.metadata.id = "a/b".into();
        assert_eq!(
            store.save(&mut bad).unwrap_err().to_string(),
            "invalid session id \"a/b\""
        );
        assert!(!store.dir().exists());

        let mut blank = Session::default();
        blank.metadata.id = "  ".into();
        store.save(&mut blank).unwrap();
        assert!(blank.metadata.id.starts_with("sess_"));
        assert!(!blank.metadata.created_at.is_zero());
        assert_eq!(blank.metadata.created_at, blank.metadata.updated_at);

        // Saving again updates the index entry in place and keeps created_at.
        let created = blank.metadata.created_at;
        store.save(&mut blank).unwrap();
        assert_eq!(blank.metadata.created_at, created);
        assert!(blank.metadata.updated_at >= created);
        assert_eq!(store.list().unwrap(), vec![blank.metadata.clone()]);

        let other = store.create(Metadata::default()).unwrap();
        assert_ne!(other.metadata.id, blank.metadata.id);
        assert_eq!(store.list().unwrap().len(), 2);
    }

    #[test]
    fn store_directory_that_is_a_file_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("sessions");
        fs::write(&blocker, "not a directory").unwrap();
        let store = Store::new(&blocker);
        let message = store.create(Metadata::default()).unwrap_err().to_string();
        assert!(
            message.starts_with("create sessions dir: mkdir "),
            "{message}"
        );
    }

    // Go: TestStoreSearchFindsTranscriptText
    #[test]
    fn search_finds_transcript_text() {
        let (_dir, store) = store();
        save_search_session(&store, "sess_a", "Auth work", "fixed login token refresh");
        save_search_session(&store, "sess_b", "Docs work", "updated readme");
        let outcome = store.search(&Ctx::background(), "token").unwrap();
        assert!(outcome.warnings.is_empty());
        assert_eq!(outcome.results.len(), 1);
        assert_eq!(outcome.results[0].metadata.id, "sess_a");
        assert_eq!(outcome.results[0].excerpt, "fixed login token refresh");
    }

    // Go: TestStoreSearchNoMatchSucceeds
    #[test]
    fn search_no_match_succeeds() {
        let (_dir, store) = store();
        save_search_session(&store, "sess_a", "Auth work", "fixed login token refresh");
        let outcome = store.search(&Ctx::background(), "missing").unwrap();
        assert!(outcome.results.is_empty() && outcome.warnings.is_empty());
        // An empty store is searched without error and without being created.
        let (_dir, empty) = self::store();
        assert!(empty
            .search(&Ctx::background(), "x")
            .unwrap()
            .results
            .is_empty());
        assert!(!empty.dir().exists());
    }

    // Go: TestStoreSearchSkipsMalformedSession
    #[test]
    fn search_skips_malformed_session() {
        let (_dir, store) = store();
        save_search_session(&store, "sess_good", "Good", "needle appears here");
        save_search_session(&store, "sess_bad", "Bad", "needle appears here too");
        fs::write(store.session_path("sess_bad"), "{bad json").unwrap();
        let outcome = store.search(&Ctx::background(), "needle").unwrap();
        assert_eq!(outcome.results.len(), 1);
        assert_eq!(outcome.results[0].metadata.id, "sess_good");
        assert_eq!(outcome.warnings.len(), 1);
        assert_eq!(outcome.warnings[0].id, "sess_bad");
    }

    /// The scenarios of conformance/test_sessions.py SearchSessions.
    #[test]
    fn search_matches_the_conformance_scenarios() {
        let (_dir, store) = store();
        let long_text = format!(
            "{}the Needle is here {}",
            "word ".repeat(30),
            "tail ".repeat(30)
        );
        seed(
            &store,
            &[
                seeded(
                    "sess_1",
                    "First",
                    "2026-03-01T10:00:00Z",
                    json!([
                        text("user", "please find the needle"),
                        text("assistant", "looking")
                    ]),
                ),
                seeded(
                    "sess_2",
                    "Second",
                    "2026-03-02T10:00:00Z",
                    json!([
                text("user", "unrelated"),
                {"role": "assistant", "content": [{"type": "tool_use", "id": "t", "name": "bash",
                    "input": {"command": "grep needle-in-tool-input"}}]},
                {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": long_text}]}]),
                ),
                seeded(
                    "sess_3",
                    "Third",
                    "2026-03-03T10:00:00Z",
                    json!([
                {"role": "user", "content": [{"type": "text", "text": "expanded skill body mentioning needle"}],
                 "display_text": "/plan   the  thing"}]),
                ),
                seeded(
                    "sess_4",
                    "Fourth",
                    "2026-03-04T10:00:00Z",
                    json!([text("user", "nothing relevant")]),
                ),
            ],
        );
        let ctx = Ctx::background();
        let search = |query: &str| -> Vec<(String, String)> {
            let outcome = store.search(&ctx, query).unwrap();
            assert!(outcome.warnings.is_empty());
            outcome
                .results
                .into_iter()
                .map(|r| (r.metadata.id, r.excerpt))
                .collect()
        };

        // Text and tool results match case-insensitively; tool input and the
        // text behind display_text do not. Newest first.
        assert_eq!(
            search("NEEDLE"),
            [
                (
                    "sess_2".to_string(),
                    format!(
                        "...ord {}the Needle is here {}tail...",
                        "word ".repeat(8),
                        "tail ".repeat(7)
                    )
                ),
                (
                    "sess_1".to_string(),
                    "please find the needle looking".to_string()
                ),
            ]
        );
        assert_eq!(
            search("/plan"),
            [("sess_3".to_string(), "/plan the thing".to_string())]
        );
        assert_eq!(
            search("  find the needle "),
            [(
                "sess_1".to_string(),
                "please find the needle looking".to_string()
            )]
        );
        assert!(search("haystack").is_empty());

        assert_eq!(
            store.search(&ctx, "  ").unwrap_err().to_string(),
            "search query is empty"
        );

        // Unreadable sessions become warnings, in listing order.
        fs::remove_file(store.session_path("sess_2")).unwrap();
        fs::write(store.session_path("sess_4"), "{broken").unwrap();
        let outcome = store.search(&ctx, "needle").unwrap();
        let ids: Vec<&str> = outcome
            .results
            .iter()
            .map(|r| r.metadata.id.as_str())
            .collect();
        assert_eq!(ids, ["sess_1"]);
        let warnings: Vec<String> = outcome
            .warnings
            .iter()
            .map(|w| format!("warning: skipped session {}: {}", w.id, w.err))
            .collect();
        assert_eq!(warnings.len(), 2);
        assert!(
            warnings[0].starts_with("warning: skipped session sess_4: parse session sess_4: "),
            "{warnings:?}"
        );
        assert_eq!(
            warnings[1],
            "warning: skipped session sess_2: session not found"
        );
    }

    #[test]
    fn search_stops_when_the_context_ends() {
        let (_dir, store) = store();
        save_search_session(&store, "sess_a", "A", "needle");
        let ctx = Ctx::background().with_cancel();
        ctx.cancel();
        assert_eq!(
            store.search(&ctx, "needle").unwrap_err().to_string(),
            "context canceled"
        );
    }

    #[test]
    fn excerpt_edges() {
        // Multi-byte text: the window is measured in characters.
        let text = format!("{}né{}", "é".repeat(60), "ü".repeat(60));
        let lowered = go_to_lower(&text);
        let index = lowered.find("né").unwrap();
        assert_eq!(
            matching_excerpt(&text, index, "né".len()),
            format!("...{}né{}...", "é".repeat(48), "ü".repeat(48))
        );
        // Exactly at the boundaries there are no ellipses.
        let text = format!("{}x{}", "a".repeat(48), "b".repeat(48));
        assert_eq!(matching_excerpt(&text, 48, 1), text);
        // An index past the end (lower-casing changed byte lengths) is clamped.
        assert_eq!(matching_excerpt("abc", 10, 2), "abc");
        assert_eq!(matching_excerpt("", 0, 0), "");
        // Go's ToLower has no final-sigma or multi-character special cases.
        assert_eq!(go_to_lower("ΌΣΟΣ İ"), "όσοσ i");
        assert_eq!(go_rune_count("aé☃".as_bytes()), 3);
        assert_eq!(go_rune_count(&"é☃".as_bytes()[1..]), 2);
    }

    // Go: TestStoreListNewestFirst
    #[test]
    fn list_newest_first() {
        let (_dir, store) = store();
        let mut older = Session::default();
        older.metadata.id = "older".into();
        older.metadata.created_at = Timestamp::now().minus(std::time::Duration::from_secs(3600));
        let mut newer = Session::default();
        newer.metadata.id = "newer".into();
        store.save(&mut older).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        store.save(&mut newer).unwrap();
        let ids: Vec<String> = store.list().unwrap().into_iter().map(|m| m.id).collect();
        assert_eq!(ids, ["newer", "older"]);
    }

    /// conformance/test_sessions.py ListSessions: offsets sort as instants,
    /// listing needs only the index, a corrupt index is an error.
    #[test]
    fn list_reads_only_the_index_and_sorts_instants() {
        let (_dir, store) = store();
        assert!(store.list().unwrap().is_empty());
        assert!(!store.dir().exists());

        seed(
            &store,
            &[
                seeded(
                    "sess_aaaa000000000001",
                    "Fix the parser",
                    "2026-03-01T10:15:00Z",
                    json!([]),
                ),
                seeded(
                    "sess_aaaa000000000002",
                    "",
                    "2026-03-03T08:00:59.123456789Z",
                    json!([]),
                ),
                seeded(
                    "sess_aaaa000000000003",
                    "Home work",
                    "2026-03-02T23:59:00+02:00",
                    json!([]),
                ),
                seeded(
                    "sess_aaaa000000000004",
                    "At home",
                    "2026-02-01T00:00:00Z",
                    json!([]),
                ),
            ],
        );
        for n in 1..=4 {
            fs::remove_file(store.session_path(&format!("sess_aaaa00000000000{n}"))).unwrap();
        }
        let items = store.list().unwrap();
        let rows: Vec<(String, String)> = items
            .iter()
            .map(|m| {
                (
                    m.id.clone(),
                    m.updated_at.to_utc().format("%Y-%m-%d %H:%M").to_string(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                (
                    "sess_aaaa000000000002".to_string(),
                    "2026-03-03 08:00".to_string()
                ),
                (
                    "sess_aaaa000000000003".to_string(),
                    "2026-03-02 21:59".to_string()
                ),
                (
                    "sess_aaaa000000000001".to_string(),
                    "2026-03-01 10:15".to_string()
                ),
                (
                    "sess_aaaa000000000004".to_string(),
                    "2026-02-01 00:00".to_string()
                ),
            ]
        );
        assert_eq!(items[0].title, "");
        assert_eq!(
            items[0].updated_at.to_string(),
            "2026-03-03T08:00:59.123456789Z"
        );
        assert_eq!(items[1].updated_at.to_string(), "2026-03-02T23:59:00+02:00");

        fs::write(store.index_path(), "{not json").unwrap();
        let message = store.list().unwrap_err().to_string();
        assert!(message.starts_with("parse session index: "), "{message}");
        fs::write(store.index_path(), "null").unwrap();
        assert!(store.list().unwrap().is_empty());
    }

    // Go: TestTitleFromTextTruncates
    #[test]
    fn title_from_text_truncates() {
        let long = format!("one two\n{}", "x".repeat(100));
        let got = title_from_text(&long);
        assert_eq!(got, format!("one two {}…", "x".repeat(71)));
        assert_eq!(got.chars().count(), 80);
        assert_eq!(title_from_text(&"é".repeat(80)), "é".repeat(80));
        assert_eq!(
            title_from_text(&"é".repeat(81)),
            format!("{}…", "é".repeat(79))
        );
        // A cut that lands after a space does not leave it before the ellipsis.
        let spaced = format!("{} tail words here", "y".repeat(78));
        assert_eq!(title_from_text(&spaced), format!("{}…", "y".repeat(78)));
        assert_eq!(
            title_from_text("  first   question\twith\n spacing "),
            "first question with spacing"
        );
        assert_eq!(title_from_text(" \n "), "");
    }

    #[test]
    fn default_dir_follows_home() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let old = std::env::var_os("HOME");
        std::env::set_var("HOME", "/home/someone");
        let dir = default_dir();
        let store = Store::default_store();
        std::env::set_var("HOME", "");
        let missing = default_dir();
        match old {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        assert_eq!(dir.unwrap(), PathBuf::from("/home/someone/.neo/sessions"));
        assert_eq!(
            store.unwrap().dir(),
            Path::new("/home/someone/.neo/sessions")
        );
        // Observed from the Go binary: "sessions: home dir: $HOME is not defined".
        assert_eq!(
            missing.unwrap_err().to_string(),
            "home dir: $HOME is not defined"
        );
    }
}
