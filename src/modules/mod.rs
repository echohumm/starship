mod c;
mod cc;
mod character;
mod cmake;
mod cmd_duration;
mod container;
mod cpp;
pub mod custom;
mod directory;
mod direnv;
mod docker_context;
mod dotnet;
mod env_var;
mod fill;
mod git_branch;
mod git_commit;
mod git_metrics;
mod git_state;
pub mod git_status;
mod golang;
mod gradle;
mod hostname;
mod java;
mod jobs;
mod kotlin;
mod line_break;
mod maven;
mod meson;
mod nix_shell;
mod nodejs;
mod package;
mod python;
mod rust;
mod shell;
mod shlvl;
mod status;
mod sudo;
mod time;
mod username;
mod utils;
mod vcsh;
mod zig;

use crate::config::ModuleConfig;
use crate::context::{Context, Detected, Shell};
use crate::module::Module;
use std::time::Instant;

/// Declares each built-in module once: the name a format string uses, which is
/// also the name of the module that renders it, and its description.
macro_rules! builtin_modules {
    ($($(#[$attribute:meta])* $name:ident: $description:literal,)*) => {
        /// Every built-in module, in alphabetical order. Default ordering is
        /// handled in configs/starship_root.rs.
        pub const ALL_MODULES: &[&str] = &[$($(#[$attribute])* stringify!($name),)*];

        fn builtin(name: &str) -> Option<Builtin> {
            match name {
                $($(#[$attribute])* stringify!($name) => Some(Builtin {
                    render: $name::module,
                    description: $description,
                }),)*
                _ => None,
            }
        }
    };
}

struct Builtin {
    render: for<'a> fn(&'a Context) -> Option<Module<'a>>,
    description: &'static str,
}

// Keep these ordered alphabetically.
builtin_modules! {
    c: "Your C compiler type",
    character: "A character (usually an arrow) beside where the text is entered in your terminal",
    cmake: "The currently installed version of CMake",
    cmd_duration: "How long the last command took to execute",
    container: "The container indicator, if inside a container.",
    cpp: "your cpp compiler type",
    directory: "The current working directory",
    direnv: "The currently applied direnv file",
    docker_context: "The current docker context",
    dotnet: "The relevant version of the .NET Core SDK for the current directory",
    fill: "Fills the remaining space on the line with a pad string",
    git_branch: "The active branch of the current Git repo",
    git_commit: "The active commit (and tag if any) of the current Git repo",
    git_metrics: "The currently added/deleted lines in your Git repo",
    git_state: "The current Git operation, and its progress",
    git_status: "Symbols representing the state of the current Git repo, filtered to your current directory",
    golang: "The currently installed version of Golang",
    gradle: "The currently installed version of Gradle",
    hostname: "The system hostname",
    java: "The currently installed version of Java",
    jobs: "The current number of jobs running",
    kotlin: "The currently installed version of Kotlin",
    line_break: "Separates the prompt into two lines",
    maven: "The Maven Wrapper version of the current project",
    meson: "The current Meson environment, if $MESON_DEVENV and $MESON_PROJECT_NAME are set",
    nix_shell: "The nix-shell environment",
    nodejs: "The currently installed version of NodeJS",
    package: "The package version of the current directory's project",
    python: "The currently installed version of Python",
    rust: "The currently installed version of Rust",
    shell: "The currently used shell indicator",
    shlvl: "The current value of SHLVL",
    status: "The status of the last command",
    sudo: "The sudo credentials are currently cached",
    time: "The current local time",
    username: "The active user's username",
    vcsh: "The currently active VCSH repository",
    zig: "The currently installed version of Zig",
}

pub fn handle<'a>(module: &str, context: &'a Context) -> Option<Module<'a>> {
    let start: Instant = Instant::now();
    let mut m: Option<Module> = match module {
        "env_var" => env_var::module(None, context),
        env if env.starts_with("env_var.") => {
            env_var::module(env.strip_prefix("env_var."), context)
        }
        custom if custom.starts_with("custom.") => {
            // SAFETY: We just checked that the module starts with "custom."
            custom::module(custom.strip_prefix("custom.").unwrap(), context)
        }
        _ => match builtin(module) {
            Some(builtin) => (builtin.render)(context),
            None => {
                eprintln!(
                    "Error: Unknown module {module}. Use starship module --list to list out all supported modules."
                );
                None
            }
        },
    };

    let elapsed = start.elapsed();
    log::trace!("Took {elapsed:?} to compute module {module:?}");
    if elapsed.as_millis() >= 1 {
        // If we take less than 1ms to compute a None, then we will not return a module at all
        // if we have a module: default duration is 0 so no need to change it
        // if we took more than 1ms we want to report that and so--in case we have None currently--
        // need to create an empty module just to hold the duration for that case
        m.get_or_insert_with(|| context.new_module(module)).duration = elapsed;
    }
    m
}

pub fn description(module: &str) -> &'static str {
    builtin(module).map_or("<no description>", |builtin| builtin.description)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn all_modules_have_description() {
        for module in ALL_MODULES {
            println!("Checking if {module:?} has a description");
            assert_ne!(description(module), "<no description>");
        }
    }
}
