//! Every icon nth draws: `PLAIN`, Unicode any terminal font has, which every
//! front-end reads through `icons()`.
//!
//! Each icon is one character one column wide. Separators, bars and
//! spinners are not icons and stay where they are drawn.

pub struct Icons {
    /// A published review document.
    pub curio: &'static str,
    /// Something worked or is chosen.
    pub ok: &'static str,
    /// Something failed.
    pub fail: &'static str,
    /// Something went wrong that did not stop the run.
    pub warn: &'static str,
    /// The highlighted row in a list.
    pub pick: &'static str,
    /// A manually named session.
    pub star: &'static str,
    /// Where something leads: a project root, a moved working directory,
    /// another session.
    pub to: &'static str,
    /// The current one of a few, such as the mode.
    pub current: &'static str,
    /// A language server, coloured by its state.
    pub dot: &'static str,
    /// How full the context window is.
    pub context: &'static str,
    /// Prompts waiting for the turn to end.
    pub queued: &'static str,
    /// The model's reasoning.
    pub thinking: &'static str,
    /// A finished turn.
    pub done: &'static str,
    /// A turn stopped before it finished.
    pub interrupted: &'static str,
    /// A request tried again.
    pub retry: &'static str,
    /// Your edits to the plan.
    pub plan_edits: &'static str,
    /// A subagent in the chat.
    pub subagent: &'static str,
    /// An instruction file that changed, in the chat.
    pub instructions: &'static str,
    /// More tabs than the header has room for.
    pub overflow: &'static str,
    /// Lower and higher effort in the model picker.
    pub effort_less: &'static str,
    pub effort_more: &'static str,
    /// A question not yet answered, and one answered.
    pub unchecked: &'static str,
    pub checked: &'static str,
    /// A model that takes images, in the model lists.
    pub image: &'static str,
    /// What the model wrote to a monitor's stdin, in its tab.
    pub stdin: &'static str,
    pub work: WorkIcons,
    pub tree: TreeIcons,
    pub tab: TabIcons,
    pub tool: ToolIcons,
    pub git: GitIcons,
}

/// In front of each tab's name in the header.
pub struct TabIcons {
    pub chat: &'static str,
    pub context: &'static str,
    pub diagnostics: &'static str,
    pub plan: &'static str,
    /// A file the model showed you.
    pub file: &'static str,
    pub monitor: &'static str,
    pub subagent: &'static str,
    pub usage: &'static str,
    /// The orchestration's work items.
    pub work: &'static str,
    /// The keyboard reference.
    pub keymaps: &'static str,
}

/// The work tab's own marks; its items otherwise reuse `ok`, `fail`, `dot`,
/// `done` and `interrupted`.
pub struct WorkIcons {
    /// An item nobody has been assigned to yet.
    pub pending: &'static str,
    /// A cycle after the current one.
    pub upcoming: &'static str,
}

/// The guides of a tree, as the work tab and `nth work` draw cycles and
/// their items.
pub struct TreeIcons {
    /// An earlier sibling's line passing by.
    pub bar: &'static str,
    /// A child with more after it.
    pub tee: &'static str,
    /// The last child.
    pub elbow: &'static str,
    /// What leads from a tee or an elbow to the child.
    pub dash: &'static str,
}

/// The mark a tool call's row starts with; `Icons::tool_icon` picks one by
/// the tool's name.
pub struct ToolIcons {
    pub read: &'static str,
    pub write: &'static str,
    pub edit: &'static str,
    pub apply_patch: &'static str,
    pub bash: &'static str,
    pub glob: &'static str,
    pub grep: &'static str,
    pub webfetch: &'static str,
    pub websearch: &'static str,
    pub skill: &'static str,
    pub question: &'static str,
    pub panel: &'static str,
    pub monitor: &'static str,
    pub task: &'static str,
    /// Every `work_*` tool.
    pub work: &'static str,
    /// Any tool without its own.
    pub other: &'static str,
}

/// The git status on the status bar.
pub struct GitIcons {
    pub conflicted: &'static str,
    pub diverged: &'static str,
    pub stashed: &'static str,
    pub staged: &'static str,
    pub renamed: &'static str,
    pub deleted: &'static str,
    pub untracked: &'static str,
}

pub static PLAIN: Icons = Icons {
    curio: "◇",
    ok: "✓",
    fail: "✗",
    warn: "!",
    pick: "→",
    star: "★",
    to: "→",
    current: "→",
    dot: "●",
    context: "◘",
    queued: ">",
    thinking: "∴",
    done: "∎",
    interrupted: "⏹",
    retry: "⟳",
    plan_edits: "±",
    subagent: "↳",
    instructions: "¶",
    overflow: "…",
    effort_less: "◂",
    effort_more: "▸",
    unchecked: "☐",
    checked: "☒",
    image: "◩",
    stdin: ">",
    work: WorkIcons {
        pending: "●",
        upcoming: "●",
    },
    tree: TreeIcons {
        bar: "│",
        tee: "├",
        elbow: "└",
        dash: "─",
    },
    tab: TabIcons {
        chat: "›",
        context: "◘",
        diagnostics: "●",
        plan: "≡",
        file: "◫",
        monitor: "$",
        subagent: "@",
        usage: "∑",
        work: "⊞",
        keymaps: "●",
    },
    tool: ToolIcons {
        read: "≡",
        write: ">",
        edit: "±",
        apply_patch: "Δ",
        bash: "$",
        glob: "*",
        grep: "/",
        webfetch: "↓",
        websearch: "?",
        skill: "✦",
        question: "?",
        panel: "▣",
        monitor: "&",
        task: "↳",
        work: "⊞",
        other: "•",
    },
    // Starship's defaults, but for those the counts' `+N` and `*N` use.
    git: GitIcons {
        conflicted: "=",
        diverged: "⇕",
        stashed: "$",
        staged: "✚",
        renamed: "»",
        deleted: "✘",
        untracked: "?",
    },
};

/// The icons every front-end draws.
pub fn icons() -> &'static Icons {
    &PLAIN
}

impl Icons {
    /// The mark for a call to the tool named `name`.
    pub fn tool_icon(&self, name: &str) -> &'static str {
        let tool = &self.tool;
        match name {
            "read" => tool.read,
            "write" => tool.write,
            "edit" => tool.edit,
            "apply_patch" => tool.apply_patch,
            "bash" => tool.bash,
            "glob" => tool.glob,
            "grep" => tool.grep,
            "webfetch" => tool.webfetch,
            "websearch" => tool.websearch,
            "skill" => tool.skill,
            "question" => tool.question,
            "panel" | "show_user" => tool.panel,
            "monitor" | "monitor_input" | "monitor_stop" => tool.monitor,
            "task" => tool.task,
            "resume_session" => self.to,
            name if name.starts_with("work_") => tool.work,
            _ => tool.other,
        }
    }

    #[cfg(test)]
    fn all(&self) -> Vec<&'static str> {
        let Icons {
            curio,
            ok,
            fail,
            warn,
            pick,
            star,
            to,
            current,
            dot,
            context,
            queued,
            thinking,
            done,
            interrupted,
            retry,
            plan_edits,
            subagent,
            instructions,
            overflow,
            effort_less,
            effort_more,
            unchecked,
            checked,
            image,
            stdin,
            work,
            tree,
            tab,
            tool,
            git,
        } = self;
        let mut all = vec![
            *curio,
            *ok,
            *fail,
            *warn,
            *pick,
            *star,
            *to,
            *current,
            *dot,
            *context,
            *queued,
            *thinking,
            *done,
            *interrupted,
            *retry,
            *plan_edits,
            *subagent,
            *instructions,
            *overflow,
            *effort_less,
            *effort_more,
            *unchecked,
            *checked,
            *image,
            *stdin,
            work.pending,
            work.upcoming,
            tree.bar,
            tree.tee,
            tree.elbow,
            tree.dash,
        ];
        all.extend([
            tab.chat,
            tab.context,
            tab.diagnostics,
            tab.plan,
            tab.file,
            tab.monitor,
            tab.subagent,
            tab.usage,
            tab.work,
        ]);
        all.extend([
            tool.read,
            tool.write,
            tool.edit,
            tool.apply_patch,
            tool.bash,
            tool.glob,
            tool.grep,
            tool.webfetch,
            tool.websearch,
            tool.skill,
            tool.question,
            tool.panel,
            tool.monitor,
            tool.task,
            tool.work,
            tool.other,
        ]);
        all.extend([
            git.conflicted,
            git.diverged,
            git.stashed,
            git.staged,
            git.renamed,
            git.deleted,
            git.untracked,
        ]);
        all
    }
}

#[cfg(test)]
mod tests {
    use unicode_width::UnicodeWidthStr;

    use super::*;

    #[test]
    fn every_icon_is_one_column() {
        for icon in PLAIN.all() {
            assert_eq!(icon.chars().count(), 1, "{icon:?}");
            assert_eq!(icon.width(), 1, "{icon:?}");
        }
    }

    #[test]
    fn tools_have_their_own_icon() {
        assert_eq!(PLAIN.tool_icon("read"), "≡");
        assert_eq!(PLAIN.tool_icon("monitor_stop"), "&");
        assert_eq!(PLAIN.tool_icon("monitor_input"), "&");
        assert_eq!(PLAIN.tool_icon("work_todo"), "⊞");
        assert_eq!(PLAIN.tool_icon("resume_session"), PLAIN.to);
        assert_eq!(PLAIN.tool_icon("mystery"), "•");
    }
}
