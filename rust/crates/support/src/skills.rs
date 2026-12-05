//! Skills: built-in and user-defined SKILL.md prompts. Port of
//! `internal/skills`.
//!
//! - Advertise: [`augment`] adds a name + description catalog to the system
//!   prompt.
//! - Expand: [`expand`] pulls a skill's body into a turn that mentions `$name`.
//! - Invoke: [`expand_invocation`] renders `/name args`.

use crate::config::first_document;
use crate::paths::{self, read_dir_sorted, read_file};
use crate::workspace;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

const FILE_NAME: &str = "SKILL.md";

/// The skills neo ships with, in product order. The bodies are shared with
/// the Go implementation.
const DEFAULT_SOURCES: [(&str, &str); 4] = [
    (
        "design",
        include_str!("../../../../internal/skills/defaults/design.md"),
    ),
    (
        "plan",
        include_str!("../../../../internal/skills/defaults/plan.md"),
    ),
    (
        "build",
        include_str!("../../../../internal/skills/defaults/build.md"),
    ),
    (
        "review",
        include_str!("../../../../internal/skills/defaults/review.md"),
    ),
];

/// One skill: how it is invoked, what it is for, and the body expanded into a
/// turn.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Skill {
    /// Invocation name (lower-cased); referenced as `$name` or `/name`.
    pub name: String,
    /// One-line summary shown in the advertised catalog.
    pub description: String,
    /// Full instructions, expanded when invoked.
    pub body: String,
    /// Source SKILL.md path, or `builtin:<name>` for a built-in.
    pub path: String,
}

/// `Display` is the complete user-facing message.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// `read <path>: <os error>`.
    #[error("{0}")]
    Read(String),
    /// `<path>: frontmatter: <yaml error>`.
    #[error("{path}: frontmatter: {message}")]
    Frontmatter { path: String, message: String },
}

/// Fresh copies of the built-in skills in product order: design, plan,
/// build, review.
pub fn defaults() -> Vec<Skill> {
    DEFAULT_SOURCES
        .iter()
        .map(|(name, source)| {
            // The embedded files are fixed at build time and covered by a
            // test; a frontmatter failure falls back to the raw file as body.
            parse_skill(name, source.as_bytes(), &format!("builtin:{name}")).unwrap_or_else(|_| {
                Skill {
                    name: (*name).to_string(),
                    description: String::new(),
                    body: source.trim().to_string(),
                    path: format!("builtin:{name}"),
                }
            })
        })
        .collect()
}

/// The built-in skills plus those discovered for a session rooted at `cwd`:
/// `$HOME/.neo/skills/<name>/SKILL.md`, then
/// `<workspace root>/.neo/skills/<name>/SKILL.md`. Later sources replace
/// earlier ones of the same name. Built-ins keep their product order at the
/// front; the rest follow sorted by name.
pub fn load(cwd: &Path) -> Result<Vec<Skill>, Error> {
    load_in(paths::home_dir().as_deref(), cwd)
}

/// [`load`] with the home directory given explicitly.
pub fn load_in(home: Option<&Path>, cwd: &Path) -> Result<Vec<Skill>, Error> {
    let builtin = defaults();
    let mut by_name: BTreeMap<String, Skill> = builtin
        .iter()
        .map(|s| (s.name.clone(), s.clone()))
        .collect();

    let mut dirs = Vec::new();
    if let Some(home) = home.filter(|h| !h.as_os_str().is_empty()) {
        dirs.push(home.join(".neo").join("skills"));
    }
    dirs.push(workspace::root(cwd).join(".neo").join("skills"));
    for dir in dirs {
        for skill in load_dir(&dir)? {
            by_name.insert(skill.name.clone(), skill);
        }
    }

    let mut out = Vec::with_capacity(by_name.len());
    for default in &builtin {
        if let Some(skill) = by_name.remove(&default.name) {
            out.push(skill);
        }
    }
    out.extend(by_name.into_values());
    Ok(out)
}

/// One skill by its case-insensitive invocation name, with or without a
/// leading slash or dollar sign.
pub fn find<'a>(skills: &'a [Skill], name: &str) -> Option<&'a Skill> {
    let name = name.trim().to_lowercase();
    let name = name.strip_prefix('/').unwrap_or(&name);
    let name = name.strip_prefix('$').unwrap_or(name);
    skills.iter().find(|s| s.name == name)
}

/// A compact UI label for an invocation name: "code-review" becomes
/// "Code review".
pub fn display_name(name: &str) -> String {
    let name = name.trim().replace(['-', '_'], " ");
    let mut chars = name.chars();
    match chars.next() {
        None => "Skill".to_string(),
        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
    }
}

fn load_dir(dir: &Path) -> Result<Vec<Skill>, Error> {
    let entries = match read_dir_sorted(dir) {
        Ok(entries) => entries,
        Err(err) if paths::is_not_exist(&err) => return Ok(Vec::new()),
        Err(err) => return Err(Error::Read(format!("read {}: {err}", dir.display()))),
    };
    let mut out = Vec::new();
    for (dir_name, is_dir) in entries {
        if !is_dir {
            continue;
        }
        let path = dir.join(&dir_name).join(FILE_NAME);
        let bytes = match read_file(&path) {
            Ok(bytes) => bytes,
            Err(err) if paths::is_not_exist(&err) => continue,
            Err(err) => return Err(Error::Read(format!("read {}: {err}", path.display()))),
        };
        let skill = parse_skill(&dir_name, &bytes, &path.to_string_lossy())?;
        if skill.body.is_empty() {
            continue; // nothing to expand
        }
        out.push(skill);
    }
    Ok(out)
}

#[derive(Debug, Default, Deserialize)]
struct Frontmatter {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

fn parse_skill(dir_name: &str, content: &[u8], path: &str) -> Result<Skill, Error> {
    let text = String::from_utf8_lossy(content);
    let (frontmatter, body) = split_frontmatter(&text);
    let mut meta = Frontmatter::default();
    if let Some(frontmatter) = frontmatter.filter(|f| !f.is_empty()) {
        meta = first_document::<Option<Frontmatter>>(frontmatter.as_bytes())
            .map_err(|message| Error::Frontmatter {
                path: path.to_string(),
                message,
            })?
            .flatten()
            .unwrap_or_default();
    }
    let name = match meta.name {
        Some(name) if !name.is_empty() => name,
        _ => dir_name.to_string(),
    };
    Ok(Skill {
        name: name.trim().to_lowercase(),
        description: meta.description.unwrap_or_default().trim().to_string(),
        body: body.trim().to_string(),
        path: path.to_string(),
    })
}

/// Separate optional leading `---`-fenced YAML frontmatter from the body.
/// Without (terminated) frontmatter the whole content is the body.
fn split_frontmatter(content: &str) -> (Option<&str>, &str) {
    let Some(rest) = content.strip_prefix("---\n") else {
        return (None, content);
    };
    // Closing fence on its own line, or at the end of the file.
    for fence in ["\n---\n", "\n---"] {
        if let Some(i) = rest.find(fence) {
            let body = rest[i + fence.len()..].trim_start_matches('\n');
            return (Some(&rest[..i]), body);
        }
    }
    (None, content)
}

/// Append a catalog of available skills (name and description only) to a base
/// system prompt. Returns `base` unchanged when there are no skills.
pub fn augment(base: &str, skills: &[Skill]) -> String {
    if skills.is_empty() {
        return base.to_string();
    }
    let mut out = String::from(base);
    out.push_str("\n\n# Available skills\n\n");
    out.push_str("Skills are focused instructions for one turn. The user invokes one by ");
    out.push_str("mentioning `$name` in a message or by running `/name args`; its instructions are then expanded into ");
    out.push_str("that turn. You may also suggest a relevant skill by name.\n");
    for skill in skills {
        out.push_str("\n- `$");
        out.push_str(&skill.name);
        out.push('`');
        if !skill.description.is_empty() {
            out.push_str(" — ");
            out.push_str(&skill.description);
        }
    }
    out
}

/// The names referenced as `$name` in `input` (regex `\$([a-zA-Z0-9_-]+)`),
/// lower-cased, in order of appearance.
fn references(input: &str) -> Vec<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        let start = i + 1;
        let mut end = start;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
        {
            end += 1;
        }
        if end > start {
            out.push(input[start..end].to_ascii_lowercase());
        }
        i = end.max(start);
    }
    out
}

/// Prefix `input` with the body of each known skill it references as `$name`
/// (in order of first mention, each at most once) and return the names
/// applied. Without a known reference the input is returned unchanged with no
/// names; an unrecognised `$foo` is left alone.
pub fn expand(input: &str, skills: &[Skill]) -> (String, Vec<String>) {
    let mut used: Vec<&Skill> = Vec::new();
    for name in references(input) {
        // The last skill of a given name wins, as in a Go map built in order.
        if let Some(skill) = skills.iter().rev().find(|s| s.name == name) {
            if !used.iter().any(|u| u.name == skill.name) {
                used.push(skill);
            }
        }
    }
    if used.is_empty() {
        return (input.to_string(), Vec::new());
    }
    let mut out = String::new();
    for skill in &used {
        out.push_str(&format!("[skill: {}]\n{}\n\n", skill.name, skill.body));
    }
    out.push_str(input);
    (out, used.iter().map(|s| s.name.clone()).collect())
}

/// Render one slash-invoked skill with optional trailing arguments.
pub fn expand_invocation(skill: &Skill, args: &str) -> String {
    let body = skill.body.trim();
    let args = args.trim();
    if args.is_empty() {
        format!("[skill: {}]\n{}", skill.name, body)
    } else {
        format!("[skill: {}]\n{}\n\nArguments:\n{}", skill.name, body, args)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;
    use tempfile::TempDir;

    const BUILTIN_NAMES: [&str; 4] = ["design", "plan", "build", "review"];

    /// A temp tree that looks like a git repo, with an isolated home.
    fn repo() -> (TempDir, PathBuf, PathBuf, PathBuf) {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("repo");
        let cwd = root.join("pkg");
        let home = base.path().join("home");
        for dir in [root.join(".git"), cwd.clone(), home.clone()] {
            fs::create_dir_all(dir).unwrap();
        }
        (base, root, cwd, home)
    }

    fn write_skill(base: &Path, name: &str, body: &str) {
        let dir = base.join(".neo").join("skills").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), body).unwrap();
    }

    fn discovered(skills: &[Skill]) -> Vec<&Skill> {
        skills
            .iter()
            .filter(|s| !s.path.starts_with("builtin:"))
            .collect()
    }

    fn skill(name: &str, description: &str, body: &str) -> Skill {
        Skill {
            name: name.into(),
            description: description.into(),
            body: body.into(),
            path: String::new(),
        }
    }

    // Go: TestDefaults_ShipInProductOrderWithBodies
    #[test]
    fn defaults_ship_in_product_order_with_bodies() {
        let got = defaults();
        assert_eq!(got.len(), BUILTIN_NAMES.len());
        for (skill, name) in got.iter().zip(BUILTIN_NAMES) {
            assert_eq!(skill.name, name);
            assert!(!skill.description.is_empty(), "{name} has no description");
            assert!(!skill.body.is_empty(), "{name} has no body");
            assert!(
                !skill.body.starts_with("---"),
                "{name} kept its frontmatter"
            );
            assert_eq!(skill.path, format!("builtin:{name}"));
        }
        assert_eq!(
            got[0].description,
            "Design a product change, feature, or bug fix"
        );
        assert!(got[3]
            .body
            .starts_with("Review the requested scope with fresh context"));
    }

    // Go: TestLoad_NoUserSkillsReturnsOnlyBuiltins
    #[test]
    fn no_user_skills_returns_only_builtins() {
        let (_base, _root, cwd, home) = repo();
        let got = load_in(Some(&home), &cwd).unwrap();
        assert!(discovered(&got).is_empty());
        let names: Vec<&str> = got.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, BUILTIN_NAMES);
    }

    // Go: TestLoad_ParsesFrontmatterAndBody
    #[test]
    fn parses_frontmatter_and_body() {
        let (_base, root, cwd, home) = repo();
        write_skill(
            &root,
            "audit",
            "---\nname: audit\ndescription: audit a diff\n---\nLook for bugs.",
        );
        let got = load_in(Some(&home), &cwd).unwrap();
        let found = discovered(&got);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "audit");
        assert_eq!(found[0].description, "audit a diff");
        assert_eq!(found[0].body, "Look for bugs.");
        assert_eq!(
            found[0].path,
            root.join(".neo/skills/audit/SKILL.md").to_string_lossy()
        );
        assert_eq!(got.last().unwrap().name, "audit");
    }

    // Go: TestLoad_NameDefaultsToDirectory
    #[test]
    fn name_defaults_to_directory() {
        let (_base, root, cwd, home) = repo();
        write_skill(
            &root,
            "Commit",
            "---\ndescription: write a commit\n---\nUse conventional commits.",
        );
        write_skill(&root, "plain", "No frontmatter at all.\n");
        let got = load_in(Some(&home), &cwd).unwrap();
        let names: Vec<&str> = discovered(&got).iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["commit", "plain"]);
        assert_eq!(find(&got, "plain").unwrap().description, "");
    }

    // Go: TestLoad_ProjectOverridesGlobal
    #[test]
    fn project_overrides_global() {
        let (_base, root, cwd, home) = repo();
        write_skill(&home, "audit", "---\ndescription: global\n---\nglobal body");
        write_skill(&home, "zeta", "only global");
        write_skill(
            &root,
            "audit",
            "---\ndescription: project\n---\nproject body",
        );
        let got = load_in(Some(&home), &cwd).unwrap();
        let found = discovered(&got);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].body, "project body");
        assert_eq!(found[1].name, "zeta");
    }

    // Go: TestLoad_UserSkillReplacesBuiltin
    #[test]
    fn user_skill_replaces_builtin() {
        let (_base, root, cwd, home) = repo();
        write_skill(
            &root,
            "review",
            "---\ndescription: house review policy\n---\nApply the house policy.",
        );
        let got = load_in(Some(&home), &cwd).unwrap();
        assert_eq!(got.len(), BUILTIN_NAMES.len());
        let review = find(&got, "/review").unwrap();
        assert_eq!(review.body, "Apply the house policy.");
        assert_eq!(review.description, "house review policy");
        assert_eq!(got[3].name, "review");
    }

    // Go: TestLoad_SkipsBodylessSkill
    #[test]
    fn skips_bodyless_skill() {
        let (_base, root, cwd, home) = repo();
        write_skill(&root, "empty", "---\ndescription: nothing\n---\n");
        fs::create_dir_all(root.join(".neo/skills/no-file")).unwrap();
        fs::write(root.join(".neo/skills/stray.md"), "not in a directory").unwrap();
        let got = load_in(Some(&home), &cwd).unwrap();
        assert!(discovered(&got).is_empty());
    }

    #[test]
    fn frontmatter_edge_cases() {
        // Unterminated frontmatter: the whole file is the body.
        let s = parse_skill("x", b"---\nname: y\nbody", "p").unwrap();
        assert_eq!(
            (s.name.as_str(), s.body.as_str()),
            ("x", "---\nname: y\nbody")
        );
        // Closing fence at end of file; scalars of any type become text.
        let s = parse_skill("x", b"---\nname: 42\ndescription: true\n---", "p").unwrap();
        assert_eq!(
            (s.name.as_str(), s.description.as_str(), s.body.as_str()),
            ("42", "true", "")
        );
        // Blank lines after the fence are dropped; unknown keys are ignored.
        let s = parse_skill(
            "x",
            b"---\nname: Zebra \nextra: 1\n---\n\n\nZebra steps.\n\n",
            "p",
        )
        .unwrap();
        assert_eq!(
            (s.name.as_str(), s.body.as_str()),
            ("zebra", "Zebra steps.")
        );
        // Empty frontmatter and null values fall back to the directory name.
        let s = parse_skill("Dir", b"---\n\n---\nbody", "p").unwrap();
        assert_eq!(s.name, "dir");
        let s = parse_skill("Dir", b"---\nname: ~\ndescription:\n---\nbody", "p").unwrap();
        assert_eq!((s.name.as_str(), s.description.as_str()), ("dir", ""));
    }

    #[test]
    fn invalid_frontmatter_is_an_error_naming_the_file() {
        let (_base, root, cwd, home) = repo();
        write_skill(&root, "bad", "---\nname: [unclosed\n---\nbody");
        let err = load_in(Some(&home), &cwd).unwrap_err();
        let prefix = format!(
            "{}: frontmatter: yaml: ",
            root.join(".neo/skills/bad/SKILL.md").display()
        );
        assert!(err.to_string().starts_with(&prefix), "{err}");
        assert!(parse_skill("x", b"---\n- a\n- b\n---\nbody", "p").is_err());
    }

    // Go: TestFindAndDisplayName
    #[test]
    fn find_and_display_name() {
        let skills = defaults();
        for query in ["review", "/review", "$review", " Review "] {
            assert_eq!(
                find(&skills, query).map(|s| s.name.as_str()),
                Some("review")
            );
        }
        assert!(find(&skills, "/nope").is_none());
        assert_eq!(display_name("code-review"), "Code review");
        assert_eq!(display_name(" snake_case_name "), "Snake case name");
        assert_eq!(display_name("  "), "Skill");
    }

    // Go: TestAugment_NoSkillsUnchanged
    #[test]
    fn augment_no_skills_unchanged() {
        assert_eq!(augment("base", &[]), "base");
    }

    // Go: TestAugment_ListsNameAndDescription
    #[test]
    fn augment_lists_name_and_description() {
        let out = augment(
            "base",
            &[
                skill("review", "audit a diff", "x"),
                skill("commit", "", "y"),
            ],
        );
        assert_eq!(
            out,
            "base\n\n# Available skills\n\nSkills are focused instructions for one turn. The user invokes one by \
             mentioning `$name` in a message or by running `/name args`; its instructions are then expanded into \
             that turn. You may also suggest a relevant skill by name.\n\n\
             - `$review` — audit a diff\n- `$commit`"
        );
    }

    // Go: TestExpand_NoReferenceUnchanged
    #[test]
    fn expand_no_reference_unchanged() {
        let skills = [skill("review", "", "B")];
        assert_eq!(
            expand("just chatting", &skills),
            ("just chatting".to_string(), vec![])
        );
        assert_eq!(expand("$review", &[]), ("$review".to_string(), vec![]));
    }

    // Go: TestExpand_UnknownReferenceLeftAlone
    #[test]
    fn expand_unknown_reference_left_alone() {
        let skills = [skill("review", "", "B")];
        assert_eq!(
            expand("echo $HOME and $nope, costs $ 5 or $$", &skills),
            ("echo $HOME and $nope, costs $ 5 or $$".to_string(), vec![])
        );
    }

    // Go: TestExpand_InjectsBodyAndReportsUse
    #[test]
    fn expand_injects_body_and_reports_use() {
        let skills = [skill("review", "", "Look for bugs.")];
        let (got, used) = expand("use the $Review skill on my diff", &skills);
        assert_eq!(used, ["review"]);
        assert_eq!(
            got,
            "[skill: review]\nLook for bugs.\n\nuse the $Review skill on my diff"
        );
    }

    // Go: TestExpand_PreservesWorkflowInstructions
    #[test]
    fn expand_preserves_workflow_instructions() {
        let body =
            "Follow this workflow:\n1. Inspect the issue\n2. Make the change\n3. Review the diff";
        let skills = [skill("implement", "", body)];
        let (got, used) = expand("use $implement for issue 183", &skills);
        assert_eq!(used, ["implement"]);
        assert!(got.contains(body));
    }

    // Go: TestExpand_EachSkillOnceInOrder
    #[test]
    fn expand_each_skill_once_in_order() {
        let skills = [skill("a", "", "AA"), skill("b", "", "BB")];
        let (got, used) = expand("$b then $a then $b again, and $$a-b", &skills);
        assert_eq!(used, ["b", "a"]);
        assert_eq!(
            got,
            "[skill: b]\nBB\n\n[skill: a]\nAA\n\n$b then $a then $b again, and $$a-b"
        );
    }

    // Go: TestExpandInvocation_IncludesBodyAndArguments
    #[test]
    fn expand_invocation_includes_body_and_arguments() {
        let review = skill("review", "", "Look for bugs.");
        assert_eq!(
            expand_invocation(&review, "internal/tui"),
            "[skill: review]\nLook for bugs.\n\nArguments:\ninternal/tui"
        );
        assert_eq!(
            expand_invocation(&review, "  \n"),
            "[skill: review]\nLook for bugs."
        );
    }

    #[test]
    fn default_helper_reads_home_from_the_environment() {
        let _guard = crate::ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (_base, _root, cwd, home) = repo();
        write_skill(&home, "zeta", "only global");
        let old = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);
        let got = load(&cwd);
        match old {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        assert_eq!(got.unwrap().last().unwrap().name, "zeta");
    }
}
