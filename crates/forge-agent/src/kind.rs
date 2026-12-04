//! What a part is and what it may do (plan 16 §2.1, §6).

/// What a part is (plan 16 §2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Skill,
    Agent,
    Rule,
    Hook,
    Command,
    Mcp,
    Adapter,
    /// A base (plan 16 §10): an adapter, a default part set and slots; no
    /// files of its own.
    Base,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Skill => "skill",
            Kind::Agent => "agent",
            Kind::Rule => "rule",
            Kind::Hook => "hook",
            Kind::Command => "command",
            Kind::Mcp => "mcp",
            Kind::Adapter => "adapter",
            Kind::Base => "base",
        }
    }

    pub fn parse(s: &str) -> Option<Kind> {
        Some(match s {
            "skill" => Kind::Skill,
            "agent" => Kind::Agent,
            "rule" => Kind::Rule,
            "hook" => Kind::Hook,
            "command" => Kind::Command,
            "mcp" => Kind::Mcp,
            "adapter" => Kind::Adapter,
            "base" => Kind::Base,
            _ => return None,
        })
    }
}

/// What a part may do on a developer's PC beyond reading and writing its
/// own text (plan 16 §6, the marketplace's badges). Undeclared use is
/// `FG-AGENT-0005`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Capability {
    /// Runs other programs (`child_process`, an MCP server's `command`, a
    /// hook command that is not `node`).
    Exec,
    /// Talks to the network (`http`, `net`, `fetch`, an MCP `url`).
    Network,
    /// Widens Claude Code's `permissions` in `settings.json`.
    Permissions,
    /// Writes, removes or renames files (`fs.writeFile`, `unlink`, …): a
    /// hook cannot be checked to write only under `.claude/`.
    FsWrite,
}

impl Capability {
    pub fn as_str(self) -> &'static str {
        match self {
            Capability::Exec => "exec",
            Capability::Network => "network",
            Capability::Permissions => "permissions",
            Capability::FsWrite => "fs-write",
        }
    }

    pub fn parse(s: &str) -> Option<Capability> {
        Some(match s {
            "exec" => Capability::Exec,
            "network" => Capability::Network,
            "permissions" => Capability::Permissions,
            "fs-write" => Capability::FsWrite,
            _ => return None,
        })
    }
}
