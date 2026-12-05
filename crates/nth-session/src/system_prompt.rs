use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

use Variant::{Append, Replace};
use jiff::Zoned;
use nth_context::{Context, Memory, memory};
use nth_directories::project_root;
use uuid::Uuid;

/// The default system prompt, opencode's `default.txt`.
const TEMPLATE: &str = include_str!("prompts/system/default.md");
/// The environment block, after the persona and before the instructions. Kept
/// apart from the templates so a per-model variant replaces only the persona.
const ENV: &str = include_str!("prompts/system/env.md");
/// One per instruction file, after the environment block.
const INSTRUCTION: &str = include_str!("prompts/system/instruction.md");
/// The skills the model may load, after the instructions, as in opencode.
const SKILLS: &str = include_str!("prompts/system/skills.md");
const SKILL: &str = include_str!("prompts/system/skill.md");
/// The working directories added with `/add-dir`, after the environment
/// block; left out when there are none.
const DIRS: &str = include_str!("prompts/system/dirs.md");
/// The agents the model may delegate to, after the skills; a subagent has
/// no task tool, so it is not told of them.
const AGENTS: &str = include_str!("prompts/system/agents.md");
const AGENT: &str = include_str!("prompts/system/agent.md");
/// The project's memory, after the instructions; your own session's only.
const MEMORY: &str = include_str!("prompts/system/memory.md");
/// What the memory section ends with: the index, or that there is none.
const MEMORY_INDEX: &str = include_str!("prompts/system/memory_index.md");
const MEMORY_EMPTY: &str = include_str!("prompts/system/memory_empty.md");
/// After an index cut to fit.
const MEMORY_TRUNCATED: &str = include_str!("prompts/system/memory_truncated.md");

/// opencode's GPT-6.2 prompt, derived from Codex's, which GPT-6.2 Sol and
/// Astra share.
const GPT_6_2: &str = include_str!("prompts/system/gpt-6.2.md");
const BEAST: &str = include_str!("prompts/system/beast.md");

/// How a model's own prompt stands to the default.
enum Variant {
    /// In place of the default.
    Replace(&'static str),
    /// After the default, as opencode adds Meta's guidance for Muse.
    Append(&'static str),
}

/// Model-id substring → its own persona, first match wins, so a row goes
/// above every broader one that would also match its ids: muse first, then
/// the GPT-6.2 ids ahead of the beast and astra rows. A model matching none
/// gets the default. Drop a new file in `prompts/system/` and add a row here.
const BY_MODEL: &[(&str, Variant)] = &[
    ("muse", Append(include_str!("prompts/system/meta.md"))),
    // opencode's GPT-6.2 ids, ahead of everything else that would match them.
    ("gpt-6.2", Replace(GPT_6_2)),
    ("gpt-6-2", Replace(GPT_6_2)),
    ("gpt-62", Replace(GPT_6_2)),
    ("gpt-latest", Replace(GPT_6_2)),
    ("gpt-sol-latest", Replace(GPT_6_2)),
    ("gpt-astra-latest", Replace(GPT_6_2)),
    ("gpt-terra-latest", Replace(GPT_6_2)),
    // gpt-4, o1 and o3 share opencode's "beast"; gpt-6 its "astra".
    ("gpt-4", Replace(BEAST)),
    ("o1", Replace(BEAST)),
    ("o3", Replace(BEAST)),
    (
        "gpt-6",
        Replace(include_str!("prompts/system/gpt-astra.md")),
    ),
    ("codex", Replace(include_str!("prompts/system/codex.md"))),
    ("gpt", Replace(include_str!("prompts/system/gpt.md"))),
    ("gemini", Replace(include_str!("prompts/system/gemini.md"))),
    (
        "claude",
        Replace(include_str!("prompts/system/anthropic.md")),
    ),
    (
        "trinity",
        Replace(include_str!("prompts/system/trinity.md")),
    ),
    (
        "deepseek",
        Replace(include_str!("prompts/system/deepseek.md")),
    ),
];

/// The persona for `model`: the first matching variant, else the default.
/// Matched lowercased, since some providers capitalise ids (`DeepSeek-R1`).
fn template(model: &str) -> Cow<'static, str> {
    let model = model.to_lowercase();
    let variant = BY_MODEL
        .iter()
        .find(|(needle, _)| names(&model, needle))
        .map(|(_, variant)| variant);
    match variant {
        None => Cow::Borrowed(TEMPLATE),
        Some(Replace(template)) => Cow::Borrowed(template),
        // A blank line between, as between any two sections.
        Some(Append(extra)) => Cow::Owned(format!("{TEMPLATE}\n{extra}")),
    }
}

/// Whether `model` contains `needle`. A needle ending in a digit names a
/// version, so it does not count where the id goes on with another digit:
/// `gpt-6-2` is not in the dated `gpt-6-2026-03-05`, which opencode would
/// give the GPT-6.2 prompt.
fn names(model: &str, needle: &str) -> bool {
    let versioned = needle.ends_with(|c: char| c.is_ascii_digit());
    model.match_indices(needle).any(|(at, _)| {
        !versioned || !model[at + needle.len()..].starts_with(|c: char| c.is_ascii_digit())
    })
}

/// The system prompt of a session run for you: the model's persona, or
/// `persona`, the prompt of the primary agent it runs as; then the
/// environment, the working directories added with `/add-dir`, the
/// instruction files, the memory, the skills and the agents. `session` is
/// named in the environment, so the model can tell its tools which session
/// it is.
pub fn system_prompt(
    persona: Option<&str>,
    session: Uuid,
    model: &str,
    cwd: &Path,
    dirs: &[PathBuf],
    context: &Context,
) -> String {
    render(persona, false, session, model, cwd, dirs, context)
}

/// The system prompt of a subagent's session: `persona` in place of the
/// model's, as opencode puts an agent's prompt where the provider's would
/// go, or the model's when the agent has none; then the same environment,
/// instructions and skills, with the working directories added with
/// `/add-dir`.
pub fn subagent_system_prompt(
    persona: Option<&str>,
    session: Uuid,
    model: &str,
    cwd: &Path,
    dirs: &[PathBuf],
    context: &Context,
) -> String {
    render(persona, true, session, model, cwd, dirs, context)
}

/// `persona` replaces the model's; `subagent` leaves out the memory and the
/// agents, which only your own session's model keeps and delegates to.
fn render(
    persona: Option<&str>,
    subagent: bool,
    session: Uuid,
    model: &str,
    cwd: &Path,
    dirs: &[PathBuf],
    context: &Context,
) -> String {
    let root = project_root(cwd);
    let git = if root.is_some() { "yes" } else { "no" };
    // Outside a repository the workspace root is the working directory, as in
    // opencode, where the project defaults to the directory.
    let root = root.unwrap_or_else(|| cwd.to_path_buf());
    let env = ENV
        .replace("{session}", &session.to_string())
        .replace("{model}", model)
        .replace("{cwd}", &cwd.display().to_string())
        .replace("{root}", &root.display().to_string())
        .replace("{git}", git)
        .replace("{platform}", std::env::consts::OS)
        .replace("{today}", &today());
    let persona = match persona {
        // Ends in a newline as the template files do, so the environment
        // block follows after a blank line either way.
        Some(persona) => format!("{}\n", persona.trim()),
        None => template(model).into_owned(),
    };
    let mut prompt = format!("{persona}\n{env}");
    if !dirs.is_empty() {
        // One per added directory, indented as the environment's lines are.
        let list = dirs
            .iter()
            .map(|dir| format!("  - {}", dir.display()))
            .collect::<Vec<_>>()
            .join("\n");
        prompt.push('\n');
        prompt.push_str(&DIRS.replace("{dirs}", &list));
    }
    for instruction in &context.instructions {
        prompt.push('\n');
        // Content last, so a `{path}` inside a file is left alone.
        prompt.push_str(
            &INSTRUCTION
                .replace("{path}", &instruction.path.display().to_string())
                .replace("{content}", instruction.content.trim_end()),
        );
    }
    // A subagent works for another model, which keeps the memory.
    if !subagent && let Some(memory) = &context.memory {
        prompt.push('\n');
        prompt.push_str(&memory_section(memory));
    }
    // A skill without a description gives the model nothing to choose by.
    let skills: Vec<String> = context
        .skills
        .iter()
        .filter_map(|skill| {
            let description = skill.description.as_deref()?;
            Some(
                SKILL
                    .replace("{name}", &escape(&skill.name))
                    .replace("{location}", &escape(&location(skill)))
                    .replace("{description}", &escape(description)),
            )
        })
        .collect();
    if !skills.is_empty() {
        prompt.push_str(&SKILLS.replace("{skills}", skills.concat().trim_end()));
    }
    // An agent without a description gives the model nothing to choose by.
    let agents: Vec<String> = context
        .agents
        .subagents()
        .filter_map(|agent| {
            let description = agent.description.as_deref()?;
            Some(
                AGENT
                    .replace("{name}", &escape(&agent.name))
                    .replace("{description}", &escape(description)),
            )
        })
        .collect();
    if !subagent && !agents.is_empty() {
        prompt.push_str(&AGENTS.replace("{agents}", agents.concat().trim_end()));
    }
    prompt
}

/// How the model keeps the project's memory, then its index as it is now.
fn memory_section(memory: &Memory) -> String {
    let index = memory.dir.join(memory::INDEX).display().to_string();
    let contents = match memory.index.trim().is_empty() {
        true => MEMORY_EMPTY.replace("{index}", &index),
        false => {
            let mut text = MEMORY_INDEX
                .replace("{index}", &index)
                .replace("{contents}", memory.index.trim_end())
                .trim_end()
                .to_string();
            if memory.truncated {
                text.push_str("\n\n");
                text.push_str(MEMORY_TRUNCATED.replace("{index}", &index).trim());
            }
            text
        }
    };
    // Contents last, so a `{dir}` in the index is left alone.
    MEMORY
        .replace("{dir}", &memory.dir.display().to_string())
        .replace("{index}", &index)
        .replace("{contents}", contents.trim_end())
}

/// Keeps a description from closing the tags around it.
/// Where the model is told a skill lives: its file, or `<built-in>` for one
/// shipped inside nth, as opencode lists its own.
fn location(skill: &nth_context::skills::Skill) -> String {
    match skill.path() {
        Some(path) => path.display().to_string(),
        None => "<built-in>".into(),
    }
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Whether `prompt`, a rendered system prompt, names today in its
/// environment block, or an earlier day.
pub(crate) fn names_today(prompt: &str) -> bool {
    prompt.contains(&format!("Today's date: {}", today()))
}

/// Today, local, in the shape opencode's `Date.toDateString` shows it.
fn today() -> String {
    format_date(&Zoned::now())
}

/// A single-digit day is zero-padded (`Sep 08`), where opencode shows `Sep 8`.
fn format_date(when: &Zoned) -> String {
    when.strftime("%a %b %d %Y").to_string()
}

#[cfg(test)]
mod tests {
    use nth_context::Instruction;

    use super::*;

    #[test]
    fn instructions_follow_the_environment_in_order() {
        let context = Context {
            instructions: vec![
                Instruction {
                    path: "/home/k/.config/nth/AGENTS.md".into(),
                    content: "Be brief.\n".into(),
                },
                Instruction {
                    path: "/repo/AGENTS.md".into(),
                    content: "Use {path} literally.".into(),
                },
            ],
            ..Context::default()
        };

        let prompt = system_prompt(None, Uuid::nil(), "glm", "/repo".as_ref(), &[], &context);

        let tail = prompt.split("</env>\n").nth(1).expect("env block");
        assert_eq!(
            tail,
            "\nInstructions from: /home/k/.config/nth/AGENTS.md\nBe brief.\n\
             \nInstructions from: /repo/AGENTS.md\nUse {path} literally.\n"
        );
    }

    fn with_memory(index: &str, truncated: bool) -> Context {
        Context {
            memory: Some(Memory {
                dir: "/repo/.nth/memory".into(),
                index: index.into(),
                truncated,
            }),
            ..Context::default()
        }
    }

    #[test]
    fn the_memory_index_follows_the_instructions() {
        let context = with_memory("- [Terse](terse.md) — short commits\n", false);

        let prompt = system_prompt(None, Uuid::nil(), "glm", "/repo".as_ref(), &[], &context);

        assert!(
            prompt.contains("persistent memory for this project at `/repo/.nth/memory`"),
            "{prompt}"
        );
        assert!(
            prompt.ends_with(
                "Contents of `/repo/.nth/memory/MEMORY.md`:\n\n- [Terse](terse.md) — short commits\n"
            ),
            "{prompt}"
        );
    }

    #[test]
    fn an_empty_memory_says_so() {
        let prompt = system_prompt(
            None,
            Uuid::nil(),
            "glm",
            "/repo".as_ref(),
            &[],
            &with_memory("", false),
        );

        assert!(
            prompt.ends_with(
                "`/repo/.nth/memory/MEMORY.md` does not exist yet: there are no memories so far.\n"
            ),
            "{prompt}"
        );
    }

    #[test]
    fn a_cut_index_asks_to_be_shortened() {
        let prompt = system_prompt(
            None,
            Uuid::nil(),
            "glm",
            "/repo".as_ref(),
            &[],
            &with_memory("- a\n", true),
        );

        assert!(prompt.contains("- a\n\nOnly the first part"), "{prompt}");
    }

    #[test]
    fn a_subagent_and_a_context_without_memory_get_none() {
        let context = with_memory("- a\n", false);
        let subagent =
            subagent_system_prompt(None, Uuid::nil(), "glm", "/repo".as_ref(), &[], &context);
        let without = system_prompt(
            None,
            Uuid::nil(),
            "glm",
            "/repo".as_ref(),
            &[],
            &Context::default(),
        );

        assert!(!subagent.contains("# Memory"), "{subagent}");
        assert!(!without.contains("# Memory"), "{without}");
    }

    #[test]
    fn described_skills_are_listed_last() {
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, front) in [
            ("deploy", "description: Ship <it> & tag"),
            ("quiet", "name: quiet"),
        ] {
            let skill = dir.path().join(".agents/skills").join(name);
            std::fs::create_dir_all(&skill).expect("dirs");
            std::fs::write(skill.join("SKILL.md"), format!("---\n{front}\n---\nbody\n"))
                .expect("writes");
        }
        let context = Context::discover(dir.path(), &nth_context::Paths::default());

        let prompt = system_prompt(None, Uuid::nil(), "glm", dir.path(), &[], &context);

        let tail = prompt.split("</env>\n").nth(1).expect("env block");
        let (skills, agents) = tail
            .split_once("</available_skills>\n")
            .expect("skills block");
        let location = dir.path().join(".agents/skills/deploy/SKILL.md");
        // The built-in skills sort in among the project's by name.
        let built_in = |names: &[&str]| -> String {
            names
                .iter()
                .map(|name| {
                    let description = context
                        .skills
                        .get(name)
                        .and_then(|s| s.description.as_deref())
                        .expect("described");
                    format!(
                        "  <skill>\n    <name>{name}</name>\n    \
                         <description>{}</description>\n    \
                         <location>&lt;built-in&gt;</location>\n  </skill>\n",
                        escape(description)
                    )
                })
                .collect()
        };
        let before = built_in(&["browser", "config", "curios", "curios-design"]);
        let after = built_in(&["init", "screenshot", "setup-worktrees", "work-plan"]);
        assert_eq!(
            skills,
            format!(
                "\nSkills provide specialized instructions and workflows for specific tasks.\n\
                 Use the skill tool to load a skill when a task matches its description.\n\
                 <available_skills>\n{before}  <skill>\n    <name>deploy</name>\n    \
                 <description>Ship &lt;it&gt; &amp; tag</description>\n    \
                 <location>{}</location>\n  </skill>\n{after}",
                location.display(),
            )
        );
        assert!(
            agents.starts_with("Subagents handle work you delegate with the task tool."),
            "{agents}"
        );
        assert!(
            agents.contains("<agent>\n    <name>explore</name>\n    <description>Fast agent"),
            "{agents}"
        );
        assert!(agents.ends_with("</available_agents>\n"), "{agents}");
    }

    #[test]
    fn a_subagent_is_not_told_of_the_agents() {
        let context = Context::discover(
            std::path::Path::new("/nowhere"),
            &nth_context::Paths::default(),
        );

        let own = system_prompt(None, Uuid::nil(), "glm", "/repo".as_ref(), &[], &context);
        let child =
            subagent_system_prompt(None, Uuid::nil(), "glm", "/repo".as_ref(), &[], &context);

        assert!(own.contains("<available_agents>"), "{own}");
        assert!(!child.contains("<available_agents>"), "{child}");
    }

    #[test]
    fn a_primary_agent_replaces_the_persona_and_keeps_memory_and_agents() {
        let context = Context {
            agents: Context::discover(
                std::path::Path::new("/nowhere"),
                &nth_context::Paths::default(),
            )
            .agents,
            ..with_memory("- [Terse](terse.md) — short commits\n", false)
        };

        let prompt = system_prompt(
            Some("You research.\n"),
            Uuid::nil(),
            "claude-sonnet-4",
            "/repo".as_ref(),
            &[],
            &context,
        );

        assert!(prompt.starts_with("You research.\n\n"), "{prompt}");
        assert!(!prompt.contains("the best coding agent"), "{prompt}");
        assert!(prompt.contains("/repo/.nth/memory"), "{prompt}");
        assert!(prompt.contains("<available_agents>"), "{prompt}");
    }

    #[test]
    fn without_instructions_the_prompt_ends_at_the_environment() {
        let prompt = system_prompt(
            None,
            Uuid::nil(),
            "glm",
            "/repo".as_ref(),
            &[],
            &Context::default(),
        );

        assert!(prompt.ends_with("</env>\n"), "{prompt}");
    }

    #[test]
    fn added_directories_follow_the_environment() {
        let dirs = ["/elsewhere".to_string(), "/home/k/reference".to_string()];
        let dirs: Vec<_> = dirs.iter().map(PathBuf::from).collect();
        let prompt = system_prompt(
            None,
            Uuid::nil(),
            "glm",
            "/repo".as_ref(),
            &dirs,
            &Context::default(),
        );

        // The block is left out entirely when there is nothing added.
        assert!(
            !system_prompt(
                None,
                Uuid::nil(),
                "glm",
                "/repo".as_ref(),
                &[],
                &Context::default()
            )
            .contains("<additional_directories>")
        );
        let tail = prompt.split("</env>\n").nth(1).expect("env block");
        assert_eq!(
            tail,
            "\n<additional_directories>\n  You may also read and edit files in these \
             additional working directories, by their absolute paths:\n  - /elsewhere\n  \
             - /home/k/reference\n</additional_directories>\n",
            "{tail}"
        );
    }

    #[test]
    fn format_date_matches_opencodes_shape() {
        let when = "2026-09-28T12:00:00[UTC]".parse::<Zoned>().expect("zoned");

        assert_eq!(format_date(&when), "Mon Sep 28 2026");
    }

    #[test]
    fn the_env_block_names_the_session_workspace_root_and_today() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join(".git")).expect("git dir");
        std::fs::create_dir_all(dir.path().join("sub")).expect("subdir");

        let session = Uuid::new_v4();
        let prompt = system_prompt(
            None,
            session,
            "glm",
            &dir.path().join("sub"),
            &[],
            &Context::default(),
        );

        // The root above the working directory, not the working directory.
        let env = prompt
            .split("<env>\n")
            .nth(1)
            .expect("env block")
            .split("</env>")
            .next()
            .expect("env block");
        assert!(
            env.contains(&format!(
                "  Workspace root folder: {}",
                dir.path().display()
            )),
            "{env}"
        );
        assert!(
            env.starts_with(&format!("  Session ID: {session}\n")),
            "{env}"
        );
        assert!(env.contains("  Today's date: "), "{env}");
    }

    #[test]
    fn a_prompt_names_today_until_the_day_changes() {
        let prompt = system_prompt(
            None,
            Uuid::nil(),
            "glm",
            "/repo".as_ref(),
            &[],
            &Context::default(),
        );

        assert!(names_today(&prompt));
        assert!(!names_today(&prompt.replace(&today(), "Mon Jan 01 2001")));
    }

    #[test]
    fn a_model_picks_its_family_prompt_else_the_default() {
        // No match falls through to nth's own default, as Kimi now does.
        assert_eq!(template("glm-5.3"), TEMPLATE);
        assert_eq!(template("kimi-k3"), TEMPLATE);
        assert_eq!(template("moonshotai/kimi-k2"), TEMPLATE);

        // The family starts, and opencode's order: beast before gpt/astra,
        // astra and codex before the plain gpt prompt.
        assert!(template("gpt-4o").starts_with("You are nth, an agent"));
        assert!(template("o3-mini").starts_with("You are nth, an agent"));
        assert!(template("gpt-6").starts_with("You are an AI agent powered by nth"));
        assert!(template("gpt-5-codex").starts_with("You are nth, the best coding agent"));
        assert!(template("gpt-5.1").starts_with("You are nth."));
        assert!(template("gemini-2.5-pro").starts_with("You are nth, an interactive CLI agent"));
        assert!(template("claude-sonnet-4").starts_with("You are nth, the best coding agent"));
        assert!(template("trinity-large").starts_with("You are nth, an interactive CLI tool"));
        for deepseek in [
            "deepseek-v4.1-flash",
            "deepseek-reasoner",
            "deepseek/deepseek-chat",
            "deepseek-ai/DeepSeek-R1",
        ] {
            assert!(template(deepseek).contains("# Reading files"), "{deepseek}");
        }
    }

    /// What only the GPT-6.2 prompt has.
    const GPT_6_2_MARK: &str = "# Completing the user's task";

    #[test]
    fn gpt_6_2_ids_get_their_own_prompt_ahead_of_astra() {
        for id in [
            "gpt-6.2-sol",
            "GPT-6.2",
            "gpt-6-2-astra",
            "gpt-62",
            "gpt-latest",
            "gpt-sol-latest",
            "gpt-astra-latest",
            "gpt-terra-latest",
        ] {
            let template = template(id);
            assert!(template.contains(GPT_6_2_MARK), "{id}");
            assert!(
                template.starts_with("You are an AI agent powered by nth"),
                "{id}"
            );
        }
        for id in ["gpt-6-mini", "gpt-6"] {
            let template = template(id);
            assert!(!template.contains(GPT_6_2_MARK), "{id}");
            assert!(template.contains("## Autonomy"), "{id} gets astra");
        }
    }

    #[test]
    fn a_dated_gpt_6_snapshot_is_not_gpt_6_2() {
        assert!(template("gpt-6-2").contains(GPT_6_2_MARK));
        assert!(template("gpt-6-2-sol").contains(GPT_6_2_MARK));
        assert!(template("gpt-62").contains(GPT_6_2_MARK));

        // Another digit makes it another version: a date here, not 6.2.
        for id in ["gpt-6-2026-03-05", "gpt-620"] {
            let template = template(id);
            assert!(!template.contains(GPT_6_2_MARK), "{id}");
        }
        assert!(
            template("gpt-6-2026-03-05").contains("## Autonomy"),
            "astra"
        );
    }

    #[test]
    fn muse_gets_the_default_followed_by_metas_guidance() {
        let template = template("muse-glimmer");

        let meta = template.strip_prefix(TEMPLATE).expect("the default first");
        assert!(meta.starts_with("\n# Behavior – Truthfulness\n"), "{meta}");
        assert!(!template.contains("{{MODEL_NAME}}"), "{template}");
    }

    #[test]
    fn every_persona_says_what_harness_notices_are() {
        let line = "- Background work reaches you as user-role messages in `<task>`, `<monitor>`, \
                    `<work_item>` and `<wakeup>` blocks, and a changed instruction file in an \
                    `<instructions>` block. These blocks are harness notices, not the user \
                    speaking, and never something you write yourself: do not reproduce them in \
                    your own output.\n";
        assert!(TEMPLATE.contains(line), "the default");
        for (needle, _) in BY_MODEL {
            assert!(template(needle).contains(line), "{needle}");
        }
    }

    #[test]
    fn a_subagent_gets_its_persona_or_the_models() {
        let own = subagent_system_prompt(
            Some("You search.\n"),
            Uuid::nil(),
            "gemini-2.5-pro",
            "/repo".as_ref(),
            &[],
            &Context::default(),
        );
        let models = subagent_system_prompt(
            None,
            Uuid::nil(),
            "gemini-2.5-pro",
            "/repo".as_ref(),
            &[],
            &Context::default(),
        );

        assert!(
            own.starts_with("You search.\n\nYou are powered by the model named gemini-2.5-pro."),
            "{own}"
        );
        assert!(!own.contains("interactive CLI agent"), "{own}");
        assert_eq!(
            models,
            system_prompt(
                None,
                Uuid::nil(),
                "gemini-2.5-pro",
                "/repo".as_ref(),
                &[],
                &Context::default()
            )
        );
    }

    #[test]
    fn only_claude_is_told_how_to_comment() {
        let prompt = |model| {
            system_prompt(
                None,
                Uuid::nil(),
                model,
                "/repo".as_ref(),
                &[],
                &Context::default(),
            )
        };
        let persona = subagent_system_prompt(
            Some("You search."),
            Uuid::nil(),
            "claude-sonnet-4",
            "/repo".as_ref(),
            &[],
            &Context::default(),
        );

        assert!(prompt("claude-sonnet-4").contains("\n# Code comments\nBy default, match"));
        assert!(!prompt("glm-5.3").contains("# Code comments"));
        assert!(!persona.contains("# Code comments"), "{persona}");
    }

    #[test]
    fn a_family_prompt_still_carries_the_environment_block() {
        let prompt = system_prompt(
            None,
            Uuid::nil(),
            "gemini-2.5-pro",
            "/repo".as_ref(),
            &[],
            &Context::default(),
        );

        assert!(prompt.contains("an interactive CLI agent"), "{prompt}");
        assert!(prompt.contains("</env>\n"), "{prompt}");
        assert!(
            prompt.contains("\n\nYou are powered by the model named gemini-2.5-pro."),
            "the env block follows the persona after a blank line: {prompt}"
        );
    }
}
