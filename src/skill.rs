//! `crawl skill`: the agent skill compiled into the binary, so it always matches this version;
//! written once under `.agents/skills/crawlapi-cli/` and linked into every agent folder found.

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::args::SkillCommand;
use crate::codes::Exit;
use crate::files::{self, io_problem};
use crate::output;
use crate::problem::Problem;
use crate::session::Session;

pub const SKILL: &str = include_str!("../skills/crawlapi-cli/SKILL.md");
const SKILL_MARKER: &str = "<!-- crawlapi-cli-skill -->";
const NAME: &str = "crawlapi-cli";
const FILE: &str = "SKILL.md";
/// Each agent's skills folder, used only when the agent's own folder (its parent) exists.
const AGENT_FOLDERS: [&str; 5] = [
    ".claude/skills",
    ".codex/skills",
    ".cursor/skills",
    ".gemini/skills",
    ".pi/agent/skills",
];

#[derive(Debug, Default, Serialize)]
pub struct Installed {
    pub skill: PathBuf,
    pub wrote_skill: bool,
    pub linked: Vec<PathBuf>,
    /// Existing files or agent folders not owned by crawlapi, left untouched.
    pub skipped: Vec<PathBuf>,
}

#[derive(Debug, Default, Serialize)]
pub struct Removed {
    pub removed: Vec<PathBuf>,
    pub skipped: Vec<PathBuf>,
}

pub fn run(session: &Session, command: &SkillCommand) -> Exit {
    let (project, installing) = match command {
        SkillCommand::Show => {
            if session.global.json {
                output::json(&serde_json::json!({"name": NAME, "content": SKILL}));
            } else {
                output::answer(SKILL);
            }
            return Exit::Ok;
        }
        SkillCommand::Install { project } => (*project, true),
        SkillCommand::Uninstall { project } => (*project, false),
    };
    let base = match base(session, project) {
        Ok(base) => base,
        Err(problem) => return session.fail(None, "find your home folder", &problem),
    };
    if installing {
        match install(&base) {
            Ok(installed) => {
                tell_installed(session, &installed);
                Exit::Ok
            }
            Err(problem) => session.fail(None, "install the skill", &problem),
        }
    } else {
        match uninstall(&base) {
            Ok(removed) => {
                if session.global.json {
                    output::json(&serde_json::to_value(&removed).expect("paths serialize"));
                } else if removed.removed.is_empty() && removed.skipped.is_empty() {
                    output::note(output::WARN, "!", "The skill was not installed here.");
                } else {
                    for path in &removed.removed {
                        output::note(output::OK, "✓", &format!("Removed {}", path.display()));
                    }
                    for other in &removed.skipped {
                        let kept = format!("{} is someone else's; left as it is", other.display());
                        output::note(output::WARN, "!", &kept);
                    }
                }
                Exit::Ok
            }
            Err(problem) => session.fail(None, "remove the skill", &problem),
        }
    }
}

/// The folder the skill goes under: this project with `--project`, else the home folder.
pub fn base(session: &Session, project: bool) -> Result<PathBuf, Problem> {
    if project {
        return Ok(session.cwd.clone());
    }
    etcetera::home_dir().map_err(|_| Problem::usage("no home folder found; set HOME"))
}

pub fn tell_installed(session: &Session, installed: &Installed) {
    if session.global.json {
        output::json(&serde_json::to_value(installed).expect("paths serialize"));
        return;
    }
    if installed.wrote_skill {
        let wrote = format!("Wrote {}", installed.skill.display());
        output::note(output::OK, "✓", &wrote);
    }
    for link in &installed.linked {
        output::note(output::OK, "✓", &format!("Linked {}", link.display()));
    }
    for other in &installed.skipped {
        let kept = format!("{} is someone else's; left as it is", other.display());
        output::note(output::WARN, "!", &kept);
    }
}

fn own_folder(base: &Path) -> PathBuf {
    base.join(".agents/skills").join(NAME)
}

fn refuse_symlink(path: &Path) -> Result<(), Problem> {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(Problem::usage(format!(
            "{} is a symlink; refusing to write through it",
            path.display()
        )));
    }
    Ok(())
}

fn is_our_skill(path: &Path) -> Result<bool, Problem> {
    let text = fs::read_to_string(path).map_err(|error| io_problem(path, &error))?;
    Ok(text == SKILL || text.contains(SKILL_MARKER))
}

/// Written whole, linked where an agent looks, and safe to run again.
pub fn install(base: &Path) -> Result<Installed, Problem> {
    let folder = own_folder(base);
    refuse_symlink(&base.join(".agents"))?;
    refuse_symlink(&base.join(".agents/skills"))?;
    refuse_symlink(&folder)?;
    let skill = folder.join(FILE);
    refuse_symlink(&skill)?;
    let mut installed = Installed {
        skill: skill.clone(),
        ..Installed::default()
    };
    if fs::symlink_metadata(&skill).is_ok() && !is_our_skill(&skill)? {
        installed.skipped.push(skill);
        return Ok(installed);
    }
    fs::create_dir_all(&folder).map_err(|error| io_problem(&folder, &error))?;
    files::write_atomic(&skill, SKILL.as_bytes(), files::SHARED)
        .map_err(|error| io_problem(&skill, &error))?;
    installed.wrote_skill = true;
    for agent in AGENT_FOLDERS.map(|folder| base.join(folder)) {
        if !agent.parent().is_some_and(Path::is_dir) {
            continue;
        }
        let link = agent.join(NAME);
        if fs::symlink_metadata(&link).is_ok() {
            if ours(&link, &folder) {
                renew(&folder, &link).map_err(|error| io_problem(&link, &error))?;
                installed.linked.push(link);
            } else {
                installed.skipped.push(link);
            }
            continue;
        }
        fs::create_dir_all(&agent).map_err(|error| io_problem(&agent, &error))?;
        place(&folder, &link).map_err(|error| io_problem(&link, &error))?;
        installed.linked.push(link);
    }
    Ok(installed)
}

/// Removes the links that point at our skill and our own skill file, never someone else's.
pub fn uninstall(base: &Path) -> Result<Removed, Problem> {
    let folder = own_folder(base);
    let mut removed = Removed::default();
    for link in AGENT_FOLDERS.map(|agent| base.join(agent).join(NAME)) {
        if ours(&link, &folder) {
            unplace(&link).map_err(|error| io_problem(&link, &error))?;
            removed.removed.push(link);
        }
    }
    refuse_symlink(&folder)?;
    let skill = folder.join(FILE);
    refuse_symlink(&skill)?;
    match fs::symlink_metadata(&skill) {
        Ok(_) => {
            if is_our_skill(&skill)? {
                fs::remove_file(&skill).map_err(|error| io_problem(&skill, &error))?;
                let _ = fs::remove_dir(&folder);
                removed.removed.push(skill);
            } else {
                removed.skipped.push(skill);
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_problem(&skill, &error)),
    }
    Ok(removed)
}

#[cfg(unix)]
fn ours(link: &Path, folder: &Path) -> bool {
    fs::read_link(link).is_ok_and(|target| target == folder)
}

#[cfg(unix)]
fn place(folder: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(folder, link)
}

/// A link already reads the skill just written.
#[cfg(unix)]
fn renew(_folder: &Path, _link: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn unplace(link: &Path) -> std::io::Result<()> {
    fs::remove_file(link)
}

/// Windows needs a privilege for symlinks, so the skill is copied; a copy is ours when it is a
/// folder holding only our skill, of this version or any other.
#[cfg(not(unix))]
fn ours(link: &Path, _folder: &Path) -> bool {
    is_our_skill(&link.join(FILE)).unwrap_or(false)
        && fs::read_dir(link).is_ok_and(|entries| entries.count() == 1)
}

#[cfg(not(unix))]
fn place(folder: &Path, link: &Path) -> std::io::Result<()> {
    fs::create_dir(link)?;
    renew(folder, link)
}

/// A copy of an older skill is brought up to this version.
#[cfg(not(unix))]
fn renew(folder: &Path, link: &Path) -> std::io::Result<()> {
    fs::copy(folder.join(FILE), link.join(FILE)).map(|_| ())
}

#[cfg(not(unix))]
fn unplace(link: &Path) -> std::io::Result<()> {
    fs::remove_file(link.join(FILE))?;
    fs::remove_dir(link)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_skill_states_its_name_and_every_exit_code() {
        assert!(SKILL.contains(&format!("name: {NAME}\n")), "{NAME}");
        for (exit, meaning, _) in crate::codes::EXITS {
            let row = format!("| {} | {meaning} |", exit as u8);
            assert!(SKILL.contains(&row), "{row}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_skills_folder_is_refused_as_a_usage_error() {
        let home = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), home.path().join(".agents")).unwrap();

        let refused = install(home.path()).unwrap_err();

        assert_eq!(refused.exit(), Exit::Usage);
        assert!(refused.message.contains("symlink"));
        assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn install_links_into_agent_folders_found_and_uninstall_removes_only_ours() {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(".claude")).unwrap();
        fs::create_dir_all(home.path().join(".cursor/skills/crawlapi-cli")).unwrap();

        let first = install(home.path()).unwrap();
        let again = install(home.path()).unwrap();
        let linked = fs::read_to_string(home.path().join(".claude/skills/crawlapi-cli/SKILL.md"));
        let removed = uninstall(home.path()).unwrap();

        assert_eq!(
            first.linked,
            [home.path().join(".claude/skills/crawlapi-cli")]
        );
        assert_eq!(
            first.skipped,
            [home.path().join(".cursor/skills/crawlapi-cli")]
        );
        assert_eq!(again.linked, first.linked);
        assert_eq!(linked.unwrap(), SKILL);
        assert_eq!(removed.removed.len(), 2);
        assert!(!home.path().join(".claude/skills/crawlapi-cli").exists());
        assert!(!home.path().join(".agents/skills/crawlapi-cli").exists());
        assert!(home.path().join(".cursor/skills/crawlapi-cli").is_dir());
        assert!(!home.path().join(".codex").exists());
    }
}
