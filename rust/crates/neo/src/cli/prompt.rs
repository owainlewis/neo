//! System prompt assembly and the built-in tool registry. Port of the
//! `chatSystem` family in `cmd/neo/main.go`.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use neo_llm::SystemBlock;
use neo_support::config::Config;
use neo_support::profile::Profile;
use neo_support::skills::{self, Skill};
use neo_support::{projectctx, workspace, Timestamp};
use neo_tools::{Bash, Glob, Grep, Registry, Tool, DEFAULT_BASH_TIMEOUT};

use super::io::Output;

/// Always loaded, so it stays short and assumes nothing about which tools are
/// registered. Behaviour that depends on a specific tool lives in the
/// capability sections below and is appended only when that tool is present:
/// `neo run` has no workflow or agent tool, and instructing a model to use
/// tools it was not given wastes tokens and invites invented calls.
pub(crate) const CHAT_SYSTEM_PROMPT: &str = include_str!("prompts/chat_system.txt");

/// Appended when the workflow tool is registered.
pub(crate) const WORKFLOW_CAPABILITY: &str = include_str!("prompts/workflow_capability.txt");

/// Appended when the agent tool is registered.
pub(crate) const SUBAGENT_CAPABILITY: &str = include_str!("prompts/subagent_capability.txt");

/// The working directory as Go's `os.Getwd` reports it: `$PWD` when it names
/// the current directory (so a path through a symlink stays as the user typed
/// it), otherwise the kernel's answer. `None` when it cannot be determined;
/// cwd-dependent capabilities are then skipped.
pub(crate) fn getwd() -> Option<PathBuf> {
    if let Some(pwd) = std::env::var_os("PWD").map(PathBuf::from) {
        if pwd.is_absolute() {
            if let (Ok(here), Ok(named)) = (std::fs::metadata("."), std::fs::metadata(&pwd)) {
                if here.dev() == named.dev() && here.ino() == named.ino() {
                    return Some(pwd);
                }
            }
        }
    }
    std::env::current_dir().ok()
}

/// The six core tools plus `extra`. An empty `cwd`/`root` means the process's
/// working directory.
pub(crate) fn new_registry(cwd: &Path, root: &Path, extra: Vec<Arc<dyn Tool>>) -> Registry {
    let mut tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(Bash {
            timeout: DEFAULT_BASH_TIMEOUT,
            cwd: cwd.to_path_buf(),
        }),
        Arc::new(Grep {
            root: root.to_path_buf(),
        }),
        Arc::new(Glob {
            root: root.to_path_buf(),
        }),
    ];
    tools.extend(neo_tools::new_file_tools());
    tools.extend(extra);
    Registry::new(tools)
}

/// Build the system prompt as ordered blocks: a stable, cacheable base (the
/// instructions plus the skill catalog) followed by uncached session context.
/// Splitting it this way lets prompt caching reuse the base across turns and
/// sessions while the project tail varies. Returns the flattened prompt and
/// the blocks. Discovery errors warn on `err_out` and keep what was loaded.
pub(crate) fn chat_system(
    cfg: &Config,
    cwd: Option<&Path>,
    skills: &[Skill],
    profile: &Profile,
    registry: Option<&Registry>,
    err_out: &Output,
) -> (String, Vec<SystemBlock>) {
    // An agent profile replaces the instructions outright rather than
    // appending to them: a personal assistant should not be carrying "run
    // tests after you change code". Everything after this block composes
    // unchanged.
    let mut instructions = if profile.body.is_empty() {
        CHAT_SYSTEM_PROMPT.to_string()
    } else {
        profile.body.clone()
    };
    instructions.push_str(&capability_sections(registry));
    let mut blocks = vec![SystemBlock {
        text: skills::augment(&instructions, skills),
        cache: cfg.prompt_caching_enabled(),
    }];
    // Dynamic tail: kept uncached and after the breakpoint so it never evicts
    // the cached base.
    if let Some(cwd) = cwd {
        let today = Timestamp::now().format_local("%Y-%m-%d");
        blocks.push(SystemBlock {
            text: environment_section(cwd, &today),
            cache: false,
        });
        if cfg.agents_file_enabled() {
            let (docs, errors) = projectctx::load(cwd);
            if let Some(errors) = errors {
                err_out.line(format!("warning: AGENTS.md: {errors}"));
            }
            let section = projectctx::augment("", &docs);
            if !section.is_empty() {
                blocks.push(SystemBlock {
                    text: section,
                    cache: false,
                });
            }
        }
    }
    let system = blocks.iter().map(|block| block.text.as_str()).collect();
    (system, blocks)
}

/// States where the agent is running, so the model does not spend a bash call
/// on `pwd` and knows today's date. These facts are fixed for the session; a
/// branch name is deliberately absent because it changes underneath us.
pub(crate) fn environment_section(cwd: &Path, today: &str) -> String {
    let mut out = String::from("\n\n# Environment\n\n");
    out.push_str(&format!(
        "Working directory: {}\n",
        prompt_value(&cwd.to_string_lossy())
    ));
    let root = workspace::root(cwd);
    if root != cwd {
        out.push_str(&format!(
            "Repository root: {}\n",
            prompt_value(&root.to_string_lossy())
        ));
    }
    out.push_str(&format!("Platform: {}\n", platform()));
    out.push_str(&format!("Today's date: {today}\n"));
    out
}

/// The operating system under the name Go's `runtime.GOOS` uses.
pub(crate) fn platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    }
}

/// Keep a discovered value on one line. A path may legally contain a newline,
/// and pasting one verbatim would let a directory name introduce its own
/// headings into the system prompt.
fn prompt_value(value: &str) -> String {
    value.replace(['\r', '\n'], " ")
}

/// The instructions for tools that are actually registered.
fn capability_sections(registry: Option<&Registry>) -> String {
    let mut out = String::new();
    let Some(registry) = registry else {
        return out;
    };
    if registry.get("workflow").is_some() {
        out.push_str(WORKFLOW_CAPABILITY);
    }
    if registry.get("agent").is_some() {
        out.push_str(SUBAGENT_CAPABILITY);
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::cli::io::testing::Buffer;
    use crate::subagent::{AgentTool, Budget, Supervisor};
    use crate::testutil::{FakeProvider, ENV_LOCK};
    use crate::workflow::WorkflowTool;

    pub(crate) fn config(yaml: &str) -> Config {
        Config::parse(yaml.as_bytes(), "test").unwrap()
    }

    fn discard() -> Output {
        Output::new(std::io::sink())
    }

    fn headless_registry() -> Registry {
        new_registry(Path::new(""), Path::new(""), vec![])
    }

    /// Mirrors what interactive chat registers, so prompt tests see the
    /// capability sections a chat session would get.
    pub(crate) fn chat_registry() -> Registry {
        let runner = Arc::new(crate::subagent::AgentRunner::new(
            FakeProvider::new(vec![]),
            "m",
        ));
        let (sup, _events) = Supervisor::new(runner, Budget::default());
        new_registry(
            Path::new(""),
            Path::new(""),
            vec![
                Arc::new(WorkflowTool::default()),
                Arc::new(AgentTool {
                    sup: Arc::new(sup),
                    dir: PathBuf::new(),
                }),
            ],
        )
    }

    fn system_for(cwd: Option<&Path>, registry: &Registry) -> (String, Vec<SystemBlock>) {
        chat_system(
            &config(""),
            cwd,
            &[],
            &Profile::default(),
            Some(registry),
            &discard(),
        )
    }

    fn blocks_containing(blocks: &[SystemBlock], want: &str) -> usize {
        blocks.iter().filter(|b| b.text.contains(want)).count()
    }

    // Go: TestHeadlessRegistryIncludesWritableTools
    #[test]
    fn headless_registry_has_the_six_core_tools() {
        assert_eq!(
            headless_registry().names(),
            [
                "bash",
                "edit_file",
                "glob",
                "grep",
                "read_file",
                "write_file"
            ]
        );
    }

    // Go: TestChatSystemScopesCapabilityGuidanceToRegisteredTools
    #[test]
    fn capability_guidance_is_scoped_to_registered_tools() {
        let dir = tempfile::tempdir().unwrap();
        let phrases = ["workflow tool", "agent tool", "subagent"];
        let (headless, _) = system_for(Some(dir.path()), &headless_registry());
        for phrase in phrases {
            assert!(
                !headless.contains(phrase),
                "headless prompt names {phrase:?}"
            );
        }
        let (chat, blocks) = system_for(Some(dir.path()), &chat_registry());
        for phrase in phrases {
            assert!(chat.contains(phrase), "chat prompt is missing {phrase:?}");
        }
        assert!(chat.contains("# Workflow checklist") && chat.contains("# Delegation"));
        assert!(blocks[0].cache);
        assert!(blocks[0].text.ends_with(SUBAGENT_CAPABILITY));
        assert!(blocks[0]
            .text
            .starts_with(&format!("{CHAT_SYSTEM_PROMPT}{WORKFLOW_CAPABILITY}")));
    }

    // Go: TestChatSystemNamesNoUnregisteredTool
    #[test]
    fn names_no_unregistered_tool() {
        let dir = tempfile::tempdir().unwrap();
        for registry in [headless_registry(), chat_registry()] {
            let (system, _) = system_for(Some(dir.path()), &registry);
            let names = registry.names();
            for candidate in ["workflow", "agent"] {
                if system.contains(&format!("{candidate} tool")) {
                    assert!(names.iter().any(|n| n == candidate));
                }
            }
        }
    }

    // Go: TestChatSystemAdvertisesBuiltInSkillsWithoutPromptBodies
    #[test]
    fn advertises_built_in_skills_without_prompt_bodies() {
        let (system, blocks) = chat_system(
            &config(""),
            None,
            &skills::defaults(),
            &Profile::default(),
            None,
            &discard(),
        );
        for want in [
            "# Available skills",
            "$design",
            "$plan",
            "$build",
            "$review",
        ] {
            assert!(system.contains(want), "missing {want:?}");
        }
        assert!(!system.contains("Design the requested change before implementation"));
        // No cwd: only the base block.
        assert_eq!(blocks.len(), 1);
    }

    // Go: TestChatSystemPreservesAgentsWorkflowInstructions
    #[test]
    fn preserves_agents_workflow_instructions() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        std::env::set_var("HOME", root.join("home"));
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let instructions = "Follow this workflow when changing code:\n1. Inspect the issue\n2. Implement the change\n3. Launch a review subagent";
        std::fs::write(root.join("AGENTS.md"), instructions).unwrap();
        let (system, blocks) = system_for(Some(&root), &chat_registry());
        assert!(blocks.len() >= 2);
        assert!(system.contains(instructions));
    }

    // Go: TestChatSystemWarnsAndExcludesEscapingAgentsSymlink
    #[test]
    fn warns_and_excludes_escaping_agents_symlink() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let base = tempfile::tempdir().unwrap();
        let base = base.path().canonicalize().unwrap();
        let root = base.join("repo");
        let cwd = root.join("pkg");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let home = base.join("home");
        std::env::set_var("HOME", &home);
        std::fs::create_dir_all(home.join(".neo")).unwrap();
        let global = "safe global instructions remain loaded";
        std::fs::write(home.join(".neo/AGENTS.md"), global).unwrap();
        let local = "safe local instructions remain loaded";
        std::fs::write(cwd.join("AGENTS.md"), local).unwrap();
        let sentinel = "outside sentinel must never enter the system prompt";
        let outside = base.join("outside-AGENTS.md");
        std::fs::write(&outside, sentinel).unwrap();
        std::os::unix::fs::symlink(&outside, root.join("AGENTS.md")).unwrap();

        let warnings = Buffer::default();
        let (system, blocks) = chat_system(
            &config(""),
            Some(&cwd),
            &[],
            &Profile::default(),
            Some(&chat_registry()),
            &warnings.output(),
        );
        assert!(!system.contains(sentinel));
        assert!(system.contains(global) && system.contains(local));
        assert_eq!(blocks_containing(&blocks, "# Project instructions"), 1);
        let warnings = warnings.text();
        assert!(warnings.starts_with("warning: AGENTS.md: "), "{warnings}");
        assert!(warnings.contains("outside workspace root"), "{warnings}");
    }

    // Go: TestChatSystemStatesTheEnvironment
    #[test]
    fn states_the_environment() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().canonicalize().unwrap();
        let (system, blocks) = system_for(Some(&cwd), &chat_registry());
        for want in [
            "# Environment".to_string(),
            format!("Working directory: {}", cwd.display()),
            format!("Platform: {}", platform()),
        ] {
            assert!(system.contains(&want), "missing {want:?}");
        }
        assert!(blocks.len() >= 2);
        assert!(blocks[0].cache);
        assert!(!blocks[1].cache);
    }

    // Go: TestEnvironmentSectionOmittedWithoutCWD
    #[test]
    fn environment_section_omitted_without_cwd() {
        let (system, blocks) = chat_system(
            &config(""),
            None,
            &[],
            &Profile::default(),
            Some(&headless_registry()),
            &discard(),
        );
        assert_eq!(system, CHAT_SYSTEM_PROMPT);
        assert_eq!(blocks.len(), 1);
    }

    // Go: TestEnvironmentSectionNamesRepositoryRootOnlyWhenDistinct
    #[test]
    fn environment_section_names_repository_root_only_when_distinct() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir(root.join(".git")).unwrap();
        let nested = root.join("pkg");
        std::fs::create_dir(&nested).unwrap();
        assert_eq!(
            environment_section(&nested, "2026-01-02"),
            format!(
                "\n\n# Environment\n\nWorking directory: {}\nRepository root: {}\nPlatform: {}\nToday's date: 2026-01-02\n",
                nested.display(),
                root.display(),
                platform()
            )
        );
        assert!(!environment_section(&root, "2026-01-02").contains("Repository root:"));
    }

    // Go: TestEnvironmentSectionKeepsValuesOnOneLine
    #[test]
    fn environment_section_keeps_values_on_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let odd = dir.path().join("odd\n# name");
        std::fs::create_dir_all(&odd).unwrap();
        let section = environment_section(&odd, "2026-01-02");
        for line in section.trim().lines() {
            assert!(
                !line.starts_with('#') || line == "# Environment",
                "{section}"
            );
        }
        assert!(section.contains("odd # name\n"));
    }

    // Go: TestChatSystem_IgnoresProjectMemoryFile
    #[test]
    fn ignores_project_memory_file() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::env::set_var("HOME", root.join("home"));
        let cwd = root.join("pkg");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::write(root.join("memory.md"), "must not enter the prompt\n").unwrap();
        let (system, blocks) = system_for(Some(&cwd), &chat_registry());
        assert_eq!(blocks_containing(&blocks, "# Project instructions"), 0);
        assert!(!system.contains("must not enter the prompt"));
    }

    // Go: TestChatSystem_AgentProfileReplacesTheBuiltInPrompt
    #[test]
    fn agent_profile_replaces_the_built_in_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let profile = Profile {
            name: "assistant".into(),
            body: "You are a calm personal assistant.".into(),
            ..Default::default()
        };
        let (system, blocks) = chat_system(
            &config(""),
            Some(dir.path()),
            &[],
            &profile,
            Some(&chat_registry()),
            &discard(),
        );
        assert!(system.starts_with("You are a calm personal assistant.\n\n# Workflow checklist"));
        assert!(!system.contains("You are neo, a coding agent"));
        assert!(system.contains("# Environment"));
        assert!(blocks[0].cache);
    }

    // Go: TestChatSystem_NoProfileKeepsTheCodingPrompt
    #[test]
    fn no_profile_keeps_the_coding_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let (system, _) = system_for(Some(dir.path()), &chat_registry());
        assert!(system.starts_with("You are neo, a coding agent"));
    }

    // Go: TestChatSystemPromptSizeBudgets
    #[test]
    fn prompt_size_budgets() {
        let base = |registry: &Registry| {
            chat_system(
                &config(""),
                None,
                &[],
                &Profile::default(),
                Some(registry),
                &discard(),
            )
            .0
        };
        assert!(base(&headless_registry()).len() <= 1400);
        assert!(base(&chat_registry()).len() <= 2600);
    }

    #[test]
    fn prompt_caching_flag_controls_the_base_block() {
        let (_, blocks) = chat_system(
            &config("features:\n  prompt_caching: false\n"),
            None,
            &[],
            &Profile::default(),
            None,
            &discard(),
        );
        assert!(!blocks[0].cache);
    }

    #[test]
    fn embedded_prompts_have_the_expected_shape() {
        assert!(CHAT_SYSTEM_PROMPT.starts_with("You are neo, a coding agent working in"));
        assert!(CHAT_SYSTEM_PROMPT.ends_with("briefly summarize what changed."));
        assert!(WORKFLOW_CAPABILITY.starts_with("\n\n# Workflow checklist\n\n"));
        assert!(SUBAGENT_CAPABILITY.starts_with("\n\n# Delegation\n\n"));
        assert_eq!(CHAT_SYSTEM_PROMPT.len(), 843);
    }
}
