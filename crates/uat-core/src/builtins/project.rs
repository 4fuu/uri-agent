//! Project-level instructions from `AGENTS.md`, frozen into new sessions.

use crate::context_block::{ContextRule, PROJECT_INSTRUCTIONS_SOURCE};
use crate::environment::display_path;
use crate::plugin::{Plugin, StartupContribution};
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

pub(super) struct ProjectInstructions {
    cwd: PathBuf,
}

impl ProjectInstructions {
    pub(super) fn new(cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
        }
    }
}

impl Plugin for ProjectInstructions {
    fn startup_contributions(&self) -> Vec<StartupContribution> {
        let path = self.cwd.join("AGENTS.md");
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(error) if error.kind() == ErrorKind::NotFound => return Vec::new(),
            Err(error) => {
                return vec![StartupContribution::Notice(format!(
                    "cannot read project instructions {}: {error}",
                    display_path(&path)
                ))];
            }
        };
        if content.trim().is_empty() {
            return Vec::new();
        }
        vec![StartupContribution::Rule(ContextRule {
            source: PROJECT_INSTRUCTIONS_SOURCE.to_string(),
            path: Some(display_path(&path)),
            body: content,
        })]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context_block::{escape_attr, render_rule_block};

    #[test]
    fn project_agents_file_becomes_a_rule_contribution() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("AGENTS.md"),
            "Build carefully.\nVerify work.",
        )
        .unwrap();
        let plugin = ProjectInstructions::new(directory.path());
        let contributions = plugin.startup_contributions();
        assert_eq!(contributions.len(), 1);
        let StartupContribution::Rule(rule) = &contributions[0] else {
            panic!("project instructions must contribute a rule");
        };
        let path = display_path(&directory.path().join("AGENTS.md"));
        assert_eq!(rule.source, PROJECT_INSTRUCTIONS_SOURCE);
        assert_eq!(rule.path.as_deref(), Some(path.as_str()));
        assert_eq!(rule.body, "Build carefully.\nVerify work.");
        assert_eq!(
            render_rule_block(rule),
            format!(
                "<uat-rule source=\"project-instructions\" path=\"{}\">\nBuild carefully.\nVerify work.\n</uat-rule>",
                escape_attr(&path)
            )
        );
    }

    #[test]
    fn missing_or_blank_project_agents_file_contributes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let plugin = ProjectInstructions::new(directory.path());
        assert!(plugin.startup_contributions().is_empty());

        fs::write(directory.path().join("AGENTS.md"), " \n\t\n").unwrap();
        assert!(plugin.startup_contributions().is_empty());
    }

    #[test]
    fn unreadable_project_agents_file_becomes_a_notice() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir(directory.path().join("AGENTS.md")).unwrap();
        let plugin = ProjectInstructions::new(directory.path());
        let contributions = plugin.startup_contributions();
        assert_eq!(contributions.len(), 1);
        let StartupContribution::Notice(notice) = &contributions[0] else {
            panic!("an unreadable project file must contribute a notice");
        };
        assert!(notice.starts_with("cannot read project instructions "));
        assert!(notice.contains("AGENTS.md"));
    }
}
