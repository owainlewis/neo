# neo-support: port notes

Rust port of the Go packages `internal/{workspace,config,session,profile,projectctx,skills,approval,auth}`.
One module per package, plus four small helper modules that reproduce Go
standard-library behaviour the files and messages depend on.

Verification (run from `rust/`):

```
cargo fmt -p neo-support --check                              -> no output, exit 0
cargo clippy -p neo-support --all-targets -- -D warnings      -> Finished `dev` profile ..., no warnings
cargo test -p neo-support                                     -> test result: ok. 145 passed; 0 failed; 0 ignored
```

## Public API

Paths are `&Path`/`PathBuf`. Every function that reads `$HOME` has an `_in`
(or `_from`) twin taking the home directory as `Option<&Path>`; tests use only
those. All error types implement `std::error::Error`; their `Display` is the
complete user-facing message, matching Go.

### `workspace`

```rust
pub fn ancestors(cwd: &Path) -> Vec<PathBuf>;          // cwd first, up to the root (or "/")
pub fn root(cwd: &Path) -> PathBuf;                    // .git file or dir marks it; else abs(cwd)
pub fn resolve_within(root: &Path, path: &Path) -> Result<PathBuf, workspace::Error>;
pub enum Error { ResolveRoot{..}, Outside{path, root}, NoExistingParent(PathBuf), EvalSymlinks(..) }
// Outside displays: path "<path>" is outside workspace root <real root>
```

### `config`

```rust
pub struct Config { pub provider: String, pub openai_auth: String, pub model: String,
                    pub subagents: Backend, pub features: Features, pub compaction: Compaction,
                    pub tool_approvals: Vec<String>, pub output: Output, /* source */ }
pub struct Backend { pub provider: String, pub model: String }
pub struct Features { pub agents_file: Option<bool>, pub skills: Option<bool>, pub prompt_caching: Option<bool> }
pub struct Compaction { pub context_window_tokens: i64 }       // 0 = unset
pub struct Output { pub verbose: Option<bool> }
pub struct Error(String);                                      // "<source>: <message>"

impl Config {
    pub fn load() -> Result<Config, Error>;                    // ./neo.yaml, $HOME/.neo/config.yaml, embedded
    pub fn load_from(cwd: &Path, home: Option<&Path>) -> Result<Config, Error>;
    pub fn embedded() -> Result<Config, Error>;
    pub fn parse(yaml: &[u8], source: &str) -> Result<Config, Error>;
    pub fn source(&self) -> &str;                              // "embedded" | "neo.yaml" | full home path
    pub fn subagents_configured(&self) -> bool;
    pub fn subscription_auth(&self) -> bool;
    pub fn agents_file_enabled(&self) -> bool;                 // default true
    pub fn skills_enabled(&self) -> bool;                      // default true
    pub fn prompt_caching_enabled(&self) -> bool;              // default true
    pub fn verbose_enabled(&self) -> bool;                     // default false
}
pub fn known_provider(provider: &str) -> bool;
pub fn default_model_for(provider: &str, openai_auth: &str) -> &'static str;
pub const OPENAI_AUTH_API_KEY: &str = "api_key";  pub const OPENAI_AUTH_SUBSCRIPTION: &str = "subscription";
pub const DEFAULT_PROVIDER / DEFAULT_MODEL / DEFAULT_OPENAI_MODEL / DEFAULT_CODEX_MODEL /
          DEFAULT_OPENROUTER_MODEL / DEFAULT_GOOGLE_MODEL / EMBEDDED_CONFIG_YAML: &str;
```

The CLI prints `config: {err}`; doctor prints `{err}` as the detail.

### `session`

```rust
pub struct Metadata { pub id, title, cwd, model, provider, openai_auth, agent: String,
                      pub created_at: Timestamp, pub updated_at: Timestamp }
pub struct Session { pub metadata: Metadata, pub messages: Vec<neo_llm::Message>, pub usage: neo_llm::Usage }
pub struct SearchResult { pub metadata: Metadata, pub excerpt: String }
pub struct SearchWarning { pub id: String, pub err: Error }
pub struct SearchOutcome { pub results: Vec<SearchResult>, pub warnings: Vec<SearchWarning> }
pub enum Error { NotFound, InvalidId(String), EmptyQuery, HomeDir(String), Read{..}, Parse{..}, Encode{..},
                 ReadIndex(..), ParseIndex(..), EncodeIndex(..), CreateDir(..), GenerateId(..), Write(..), Context(..) }
impl Error { pub fn is_not_found(&self) -> bool }              // Go: errors.Is(err, session.ErrNotFound)

pub fn default_dir() -> Result<PathBuf, Error>;                // $HOME/.neo/sessions
impl Store {
    pub fn default_store() -> Result<Store, Error>;
    pub fn new(dir: impl Into<PathBuf>) -> Store;
    pub fn dir(&self) -> &Path;
    pub fn create(&self, metadata: Metadata) -> Result<Session, Error>;
    pub fn load(&self, id: &str) -> Result<Session, Error>;
    pub fn save(&self, session: &mut Session) -> Result<(), Error>;   // fills id/created_at/title, stamps updated_at
    pub fn list(&self) -> Result<Vec<Metadata>, Error>;               // index only, newest updated_at first
    pub fn search(&self, ctx: &neo_base::Ctx, query: &str) -> Result<SearchOutcome, Error>;
}
pub fn title_from_messages(messages: &[Message]) -> String;
pub fn title_from_text(text: &str) -> String;
```

CLI usage: `list sessions: {err}`, `search sessions: {err}`,
`warning: skipped session {w.id}: {w.err}`, `sessions: {err}` for
`default_store`, and `meta.updated_at.format_local("%Y-%m-%d %H:%M")`.

### `timestamp` (re-exported as `neo_support::Timestamp`)

```rust
pub struct Timestamp(/* chrono::DateTime<FixedOffset> */);     // Copy, Ord/Eq by instant, Default = Go zero time
impl Timestamp {
    pub fn now() -> Self;  pub fn zero() -> Self;  pub fn is_zero(&self) -> bool;
    pub fn parse(text: &str) -> Result<Self, chrono::ParseError>;
    pub fn datetime(&self) -> chrono::DateTime<chrono::FixedOffset>;
    pub fn to_utc(&self) -> chrono::DateTime<chrono::Utc>;
    pub fn to_local(&self) -> chrono::DateTime<chrono::Local>;         // honours TZ
    pub fn format_local(&self, strftime: &str) -> String;
    pub fn plus(&self, d: Duration) -> Self;  pub fn minus(&self, d: Duration) -> Self;
    pub fn to_rfc3339_nano(&self) -> String;                           // also Display and JSON
}
```

### `profile`

```rust
pub struct Profile { pub name: String, pub body: String, pub path: PathBuf }
pub enum Error { NameRequired, NameIsPath(String), NotFound{name, suffix}, Read(String) }
pub fn load(cwd: &Path, name: &str) -> Result<Profile, Error>;
pub fn load_in(home: Option<&Path>, cwd: &Path, name: &str) -> Result<Profile, Error>;
pub fn list(cwd: &Path) -> Result<Vec<Profile>, Error>;        // sorted by name, project shadows home
pub fn list_in(home: Option<&Path>, cwd: &Path) -> Result<Vec<Profile>, Error>;
```

`load` trims and lower-cases the name itself. The CLI prints the error as is
(`agent "ghost" not found; ...`) and `agents: {err}` for `list`.

### `projectctx`

```rust
pub struct Doc { pub path: String, pub content: String }
pub struct LoadErrors(pub Vec<String>);                        // Display joins with "\n" (Go errors.Join)
pub fn load(cwd: &Path) -> (Vec<Doc>, Option<LoadErrors>);
pub fn load_in(home: Option<&Path>, cwd: &Path) -> (Vec<Doc>, Option<LoadErrors>);
pub fn augment(base: &str, docs: &[Doc]) -> String;
```

The CLI prints `warning: AGENTS.md: {errors}` and still uses the returned docs.

### `skills`

```rust
pub struct Skill { pub name: String, pub description: String, pub body: String, pub path: String }
pub enum Error { Read(String), Frontmatter{path, message} }
pub fn defaults() -> Vec<Skill>;                               // design, plan, build, review ("builtin:<name>")
pub fn load(cwd: &Path) -> Result<Vec<Skill>, Error>;
pub fn load_in(home: Option<&Path>, cwd: &Path) -> Result<Vec<Skill>, Error>;
pub fn find<'a>(skills: &'a [Skill], name: &str) -> Option<&'a Skill>;
pub fn display_name(name: &str) -> String;
pub fn augment(base: &str, skills: &[Skill]) -> String;
pub fn expand(input: &str, skills: &[Skill]) -> (String, Vec<String>);   // (text, names used; empty = unchanged)
pub fn expand_invocation(skill: &Skill, args: &str) -> String;
```

### `approval`

```rust
pub struct Matcher { /* rules */ }                              // Clone, Default (matches nothing)
impl Matcher {
    pub fn new<I: IntoIterator<Item = S>, S: Into<String>>(rules: I) -> Self;
    pub fn requires(&self, tool: &str, args: &serde_json::Map<String, serde_json::Value>) -> bool;
}
```

`args` is `neo_llm::Input`.

### `auth`

```rust
pub const PROVIDER_OPENAI_CODEX: &str = "openai-codex";
pub const LOGIN_REQUIRED_HINT: &str = "run `neo login`";
pub const REFRESH_SKEW: Duration = 5 minutes;

pub struct Error { /* message, login_required */ }             // Clone, Eq
impl Error {
    pub fn new(message: impl Into<String>) -> Self;                     // transient / plain
    pub fn login_required(message_before_hint: impl Into<String>) -> Self;
    pub fn is_login_required(&self) -> bool;                            // Go: errors.Is(err, ErrLoginRequired)
    pub fn context(self, prefix: &str) -> Self;                         // "prefix: <msg>", keeps the mark
}

pub struct Credentials { pub access_token: String, pub refresh_token: String,
                         pub expires_at: Timestamp, pub account_id: String }
impl Credentials { pub fn expired(&self, skew: Duration) -> bool }

impl Store {                                                    // ~/.neo/auth.json, 0600 in a 0700 dir, atomic
    pub fn new(path: impl Into<PathBuf>) -> Store;
    pub fn default_store() -> Result<Store, Error>;
    pub fn path(&self) -> &Path;
    pub fn get(&self, key: &str) -> Result<Option<Credentials>, Error>;
    pub fn set(&self, key: &str, credentials: Credentials) -> Result<(), Error>;
    pub fn delete(&self, key: &str) -> Result<(), Error>;
}

pub type RefreshFn = Arc<dyn Fn(Ctx, String) -> BoxFuture<'static, Result<Credentials, Error>> + Send + Sync>;
impl TokenSource {                                              // Send + Sync; calls are serialised
    pub fn new(store: Store, key: impl Into<String>) -> TokenSource;
    pub fn with_http_client(self, client: reqwest::Client) -> Self;
    pub fn with_endpoints(self, endpoints: Endpoints) -> Self;
    pub fn with_refresher(self, refresher: RefreshFn) -> Self;
    pub async fn token(&self, ctx: &Ctx) -> Result<Credentials, Error>;
}

pub struct Endpoints { pub user_code_url, device_token_url, device_verify_url, device_redirect, token_url: String }
impl Endpoints { pub fn openai() -> Endpoints; pub fn with_base(base: &str) -> Endpoints }   // Default = openai()
pub type OnDeviceCode = Box<dyn FnOnce(&str, &str) + Send>;
pub struct LoginOptions { pub on_device_code: Option<OnDeviceCode>, pub http_client: Option<reqwest::Client>,
                          pub timeout: Option<Duration>, pub endpoints: Endpoints }           // Default
pub async fn login_openai(ctx: &Ctx, options: LoginOptions) -> Result<Credentials, Error>;
pub async fn refresh_openai(ctx: &Ctx, client: Option<&reqwest::Client>, endpoints: &Endpoints,
                            refresh_token: &str) -> Result<Credentials, Error>;
pub fn account_id_from_token(token: &str) -> Result<String, Error>;
```

Exact messages: `not logged in: run \`neo login\``,
`session expired and no refresh token; run \`neo login\``, `refresh token: ...`,
`persist refreshed token: ...`, `openai token endpoint 400: <body>; run \`neo login\``.
The provider adapter should treat `is_login_required()` as permanent (no retry)
and everything else as retryable, as `cmd/neo/provider.go` does.

### Helpers (public because the CLI needs the same behaviour)

```rust
gofmt::quote(&str) -> String            // fmt %q
gofmt::duration(Duration) -> String     // time.Duration.String(): "15m0s", "500ms"
gojson::to_vec_indent(&T) -> Result<Vec<u8>, serde_json::Error>   // json.MarshalIndent(v, "", "  ")
gojson::indent(&[u8]) -> Vec<u8>
paths::home_dir() -> Option<PathBuf>    // $HOME, None when unset or empty
paths::clean / abs / eval_symlinks / read_file / read_dir_sorted / is_not_exist
paths::HOME_NOT_DEFINED                 // "$HOME is not defined"
```

`gojson::to_vec_indent` gives exactly the `neo run --json` encoding described in
PORT_STATUS (two-space indent; `<`, `>`, `&` escaped), minus the trailing newline.

## Dependencies

| Crate | Why |
| --- | --- |
| `neo-base`, `neo-llm`, `tokio`, `reqwest`, `serde`, `serde_json`, `thiserror` | workspace dependencies |
| `serde_yaml_ng` 0.10 | `neo.yaml` and SKILL.md frontmatter. Chosen over `serde_yaml` 0.9: same code base and API, but maintained (serde_yaml is archived and flagged unmaintained by RUSTSEC, which makes `cargo audit` noisy). Pulls `unsafe-libyaml`, as serde_yaml does. Verified against the Go binary for the cases below. |
| `chrono` 0.4 (`std`, `clock` only) | RFC 3339 parsing with offsets, nanosecond precision, and local-zone display honouring `TZ`. |
| `libc` 0.2 | Only the `O_NOFOLLOW` constant for the AGENTS.md read; already in the tree through tokio. No `unsafe`. |
| `tempfile` 3 (dev) | test directories, same as neo-base. |

Not added: `regex` (the `$name` scanner is ten lines), `base64` (one decoder for
the JWT payload), `getrandom`/`rand` (session ids read 8 bytes from
`/dev/urandom`), `serde_urlencoded`/reqwest's `json` feature (bodies are built by
hand so the form encoding matches Go's `url.Values.Encode`).

## Go tests ported

| Package | Go tests | Ported | Rust tests in module | Notes |
| --- | --- | --- | --- | --- |
| workspace | 6 | 6 | 9 | |
| config | 33 | 33 | 36 | provider-default, features and verbose tests merged into table tests (named in comments) |
| session | 8 | 8 | 19 | |
| profile | 6 | 6 | 10 | |
| projectctx | 12 | 12 | 15 | includes the symlink-swap race test |
| skills | 16 | 16 | 19 | |
| approval | 2 | 2 | 3 | |
| auth | 9 | 9 | 20 | local 127.0.0.1 server in a thread instead of httptest; clients built with `no_proxy()` |
| helpers | - | - | 14 | gofmt, gojson, paths, timestamp |

None skipped. Each ported test carries a `// Go: TestName` comment. Extra tests
assert the exact strings from `conformance/test_{config,context,sessions,doctor,interactive}.py`
and `test_cli.Agents`, and strings observed from the prebuilt Go binary.

Rust-written session and auth files were checked against the Go binary
(`neo sessions`, `neo sessions search`, `neo doctor`): they load, and the bytes
have the same shape (field order, omitted fields, `null` messages, escaping,
re-indented raw blocks, modes 0600/0755/0700).

## Judgement calls

- **YAML decoding follows yaml.v3, not YAML 1.2 strictness**, checked against the
  Go binary: any scalar is accepted as text for a string field (`model: 5` is
  `"5"`); null leaves the default; `yes/no/on/off/y/n` are accepted for booleans
  but a quoted `"false"` is an error; `1_000` and `1e6` are accepted for
  `context_window_tokens` but a quoted `"5"` is an error; a null `tool_approvals`
  entry is dropped; duplicate keys are errors; only the first document of a
  multi-document file is read; `permissions`/`phases` are detected before normal
  decoding.
- **YAML error text** is `<source>: yaml: <library message>`. The `yaml: ` prefix
  matches Go; the text after it is serde_yaml_ng's, not yaml.v3's.
- **projectctx read**: Go reads through `os.Root`. Here the file is validated with
  `workspace::resolve_within` and then the fully resolved path is opened with
  `O_NOFOLLOW`. A final component swapped for a symlink after validation fails to
  open (the ported race test passes); a swapped *intermediate directory* is not
  covered, which `os.Root` would catch.
- **`filepath.EvalSymlinks` is reimplemented** (`paths::eval_symlinks`) rather
  than using `fs::canonicalize`, so errors name the missing component exactly as
  Go does (`lstat <target>: no such file or directory`, `EvalSymlinks: too many links`).
- **Session search and context**: `search` takes a `&Ctx` like Go. When the
  context ends mid-search Go returns the partial results with the error; this
  returns only the error.
- **`Session::messages` is a `Vec`**; an empty one is written as `null`. Go writes
  `[]` for a session loaded from a file that had `[]` and then saved while still
  empty. Both read back the same.
- **`auth::Error` is one struct with a `login_required` mark** instead of a
  sentinel error, because the mark has to survive `refresh token: ...` wrapping.
- **Device-code timeouts** use `Ctx::with_timeout`; like Go, a deadline that
  lands inside a request reports `Post "<url>": context deadline exceeded`, one
  that lands between polls reports `device-code login timed out after <d>`.
- **Session ids** come from `/dev/urandom` (Unix only, like `neo_base::atomicfile`).
- `skills::defaults()` cannot fail: Go panics if an embedded default is broken;
  here a test covers the embedded files and the fallback is the raw file body.

## Known differences from Go

- Error text that comes from a library rather than neo differs after neo's own
  prefix: YAML errors, JSON errors (`parse session <id>: ...`,
  `parse <auth.json>: ...`), time parse errors, and HTTP transport errors after
  `Post "<url>": `. The conformance suite only asserts the prefixes.
- A non-mapping top-level YAML document reports
  `yaml: cannot unmarshal !!seq into a configuration mapping` (Go:
  `yaml: unmarshal errors:\n  line 1: cannot unmarshal !!seq into map[string]yaml.Node`).
- YAML merge keys (`<<: *anchor`) are not applied to config structs; yaml.v3
  applies them. Plain anchors and aliases work.
- yaml.v3 keeps a scalar's original spelling for string fields; so does this
  port (`model: 1.50` is `"1.50"`), except that YAML 1.1 legacy octal (`0777`) for
  `context_window_tokens` is not recognised.
- Paths that are not valid UTF-8 are rendered lossily in `Doc::path`,
  `Skill::path` and messages. File contents that are not valid UTF-8 are read
  lossily (Go keeps the bytes).
- `gofmt::quote` approximates Go's printable-character table (controls,
  non-ASCII spaces and common format characters are escaped).
- Lower-casing of agent and skill names uses Rust's Unicode tables; Go's differ
  for a handful of characters outside ASCII. Session search uses a per-character
  mapping that matches Go's `strings.ToLower` (no final-sigma rule).
- JSON keys are matched case-sensitively when reading session and auth files
  (Go matches case-insensitively). Files written by either implementation use
  the exact names.
- Numbers inside tool input are re-serialised by serde_json; very large or
  exponent-form floats may be spelled differently from Go.

## Suspected Go bugs (behaviour kept unless noted)

1. **Search excerpt index drift** (`session.matchingExcerpt`): the match index is
   found in the lower-cased transcript but applied to the original text. When
   lower-casing changes a character's UTF-8 length before the match (for example
   U+023A, U+0130) the excerpt window drifts, and if the index lands past the end
   of the original text Go panics with a slice-bounds error. The drift is kept;
   the out-of-range case is clamped instead of panicking.
2. **`skills.DisplayName` upper-cases the first byte**, not the first character.
   A name starting with a non-ASCII character becomes U+FFFD followed by stray
   continuation bytes in Go. Here a non-ASCII first character is left unchanged.
3. **`profile.Load` path check**: `name != filepath.Base(name)` never fires for a
   name without a slash, so `..` passes validation and is reported as "not found"
   rather than "must not contain a path". Kept.
4. **`Store.Create` timestamps**: `UpdatedAt` is set to `CreatedAt` and then
   immediately overwritten by `Save`, so a new session's two timestamps differ by
   microseconds. Kept.
5. **Session index when `$HOME` layout is odd**: `Load` on a path whose parent is
   a regular file reports `read session <id>: ... not a directory` rather than
   "session not found" (only ENOENT counts as missing). Kept.

## For the owners of the frozen crates

- `neo_llm::Role` is a closed enum. Go's `Role` is a string, so a session file
  with any other role value loads in Go and fails here with
  `parse session <id>: unknown variant ...`. No such files are known.
- `neo_llm::ContentBlock::raw` keeps the bytes it was read with. A raw block read
  back from a session file is therefore pretty-printed (both Go and this crate
  re-indent raw JSON on save). Go compacts `json.RawMessage` when marshalling a
  provider request; the provider adapters must do the same (or tolerate the
  whitespace) for byte-stable replay after resume.
- `neo_base::atomicfile::Error::CreateDir` etc. are used as is.

## Environment notes

- Tests never touch the real home directory. Tests that change `HOME`, `TZ` or
  the working directory hold `crate::ENV_LOCK`.
- The transport that delivered this code decoded backslash-u escapes in test
  sources once; two tests build such expectations from an explicit backslash
  for that reason.
