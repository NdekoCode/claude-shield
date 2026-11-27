//! The skills and agents the install writes into ~/.claude. They are compiled in, so a copy of
//! the binary installs and plans without the checkout.

pub struct Asset {
    pub name: &'static str,
    pub text: &'static str,
}

/// Each skill is ~/.claude/skills/<name>/SKILL.md.
pub const SKILLS: [Asset; 3] = [
    Asset { name: "shield-plan", text: include_str!("../templates/skills/shield-plan/SKILL.md") },
    Asset { name: "shield-handoff", text: include_str!("../templates/skills/shield-handoff/SKILL.md") },
    Asset { name: "shield-unstuck", text: include_str!("../templates/skills/shield-unstuck/SKILL.md") },
];

/// Each agent is ~/.claude/agents/<name>.md.
pub const AGENTS: [Asset; 2] = [
    Asset { name: "shield-scout", text: include_str!("../templates/agents/shield-scout.md") },
    Asset { name: "shield-builder", text: include_str!("../templates/agents/shield-builder.md") },
];

pub fn names(assets: &[Asset]) -> Vec<&'static str> {
    let mut found = Vec::new();
    for asset in assets {
        found.push(asset.name);
    }
    found
}

pub fn skill(name: &str) -> Option<&'static str> {
    let found = SKILLS.iter().find(|skill| skill.name == name);
    found.map(|skill| skill.text)
}
