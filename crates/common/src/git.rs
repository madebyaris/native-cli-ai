//! Running git against a chosen directory.

use std::process::Command;

/// Variables that make git act on a repository other than the one around its working
/// directory. Git sets some of them for hooks, so anything started by a hook inherits them.
/// This is `git rev-parse --local-env-vars` without `GIT_CONFIG_PARAMETERS` and
/// `GIT_CONFIG_COUNT`, which carry `git -c` settings that are meant to carry over.
const REPOSITORY_VARS: [&str; 13] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// A `git` command that finds its repository from the directory it is pointed at. Use it for
/// anything that writes; an inherited `GIT_DIR` would silently redirect the write.
pub fn command() -> Command {
    let mut command = Command::new("git");
    for name in REPOSITORY_VARS {
        command.env_remove(name);
    }
    command
}

#[cfg(test)]
mod tests {
    #[test]
    fn inherited_repository_variables_are_removed() {
        let command = super::command();
        for name in super::REPOSITORY_VARS {
            assert!(
                command
                    .get_envs()
                    .any(|(key, value)| key == name && value.is_none()),
                "{name} would be inherited"
            );
        }
    }
}
