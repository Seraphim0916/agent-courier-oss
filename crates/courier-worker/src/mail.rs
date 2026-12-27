//! Copy a letter into a mailbox. Never overwrite. Cross-project is a request.

use crate::model::{
    cannot, mailbox_dir, read_roster, require_on, target_id, validate_label, write_tmp, Env, Project,
};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Party {
    pub project: String,
    pub name: Option<String>,
}

impl Party {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let (project, name) = match raw.split_once('.') {
            Some((_, name)) if name.is_empty() || name.contains('.') => {
                return Err(format!("{raw:?} must be PROJECT or PROJECT.NAME (one dot)"));
            }
            Some((project, name)) => (project, Some(name)),
            None => (raw, None),
        };
        validate_label("project", project)?;
        if let Some(name) = name {
            validate_label("name", name)?;
        }
        Ok(Self { project: project.into(), name: name.map(String::from) })
    }

    fn token(&self) -> String {
        match &self.name {
            Some(name) => target_id(&self.project, name),
            None => self.project.clone(),
        }
    }

    pub fn mailbox_name(&self) -> &str {
        self.name.as_deref().unwrap_or("controller")
    }
}

/// Letters the courier would actually announce: visible, stable, non-empty files.
fn is_letter_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let unfinished = [".tmp", ".part", ".swp", ".icloud", ".crdownload", ".download"];
    !(name.is_empty()
        || name.starts_with('.')
        || name.ends_with('~')
        || unfinished.iter().any(|suffix| lower.ends_with(suffix))
        || lower.contains(".tmp.")
        || lower.contains(".bak"))
}

fn letter_names(dir: &Path) -> Result<Vec<String>, String> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).map_err(cannot("read", dir))? {
        let entry = entry.map_err(cannot("read", dir))?;
        let Some(name) = entry.file_name().to_str().map(String::from) else {
            continue;
        };
        if is_letter_name(&name) {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).map_err(cannot("stat", &path))?;
            if meta.is_file() && meta.len() > 0 {
                names.push(name);
            }
        }
    }
    names.sort();
    Ok(names)
}

/// The letters no report names. A report names a letter when the letter's file name appears in
/// the report's file name or in its text (first 256 KiB).
pub fn unreported(mailbox: &Path, reports: &Path) -> Result<Vec<String>, String> {
    let mut letters = letter_names(mailbox)?;
    if letters.is_empty() {
        return Ok(letters);
    }
    for report in letter_names(reports)? {
        let bytes = fs::read(reports.join(&report)).unwrap_or_default();
        let start = &bytes[..bytes.len().min(256 * 1024)];
        letters.retain(|letter| {
            let mut words = start.windows(letter.len());
            !report.contains(letter) && !words.any(|word| word == letter.as_bytes())
        });
    }
    Ok(letters)
}

pub fn send_letter(
    env: &Env,
    projects: &[Project],
    from_raw: &str,
    to_raw: &str,
    file: &Path,
) -> Result<PathBuf, String> {
    let from = Party::parse(from_raw)?;
    let to = Party::parse(to_raw)?;
    require_on(projects, &from.project)?;
    require_on(projects, &to.project)?;
    let same_project = from.project == to.project;
    let to_name = to.mailbox_name();
    if !same_project && to_name != "controller" {
        return Err(format!("a project may send to another project's controller only, not to {to_raw}"));
    }
    let rows = read_roster(&env.mail_root, &to.project)?;
    if let Some(row) = rows.iter().find(|row| row.name == to_name) {
        if row.state == "closing" || row.state == "closed" {
            let worker = target_id(&to.project, to_name);
            return Err(format!("worker {worker} is {}; not sending", row.state));
        }
    }
    let dir = mailbox_dir(&env.mail_root, &to.project, to_name);
    if !dir.is_dir() {
        return Err(format!("mailbox does not exist: {} (add or open the recipient first)", dir.display()));
    }
    let shown = file.display();
    let source_name =
        file.file_name().and_then(|s| s.to_str()).ok_or_else(|| format!("file name is not usable: {shown}"))?;
    if !is_letter_name(source_name) {
        return Err(format!(
            "refusing to send {source_name:?}: hidden, temporary, or empty names are not letters"
        ));
    }
    let meta = fs::symlink_metadata(file).map_err(cannot("read", file))?;
    if !meta.is_file() {
        return Err(format!("refusing to send non-file {shown}"));
    }
    if meta.len() == 0 {
        return Err(format!("refusing to send empty file {shown}"));
    }
    let name = format!("{}--{source_name}", from.token());
    if name.len() > 240 {
        return Err("destination file name is too long".into());
    }
    let dest = dir.join(&name);
    let overwrite = || format!("refusing to overwrite {}", dest.display());
    if dest.exists() {
        return Err(overwrite());
    }
    let mut body = fs::read(file).map_err(cannot("read", file))?;
    if !same_project {
        let banner = format!("Request from project {}. Not an approval by the operator.\n", from.project);
        body.splice(..0, banner.into_bytes());
    }
    let tmp = dir.join(format!("{name}.tmp"));
    write_tmp(&tmp, &body)?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644)).map_err(cannot("set mode on", &tmp))?;
    if dest.exists() {
        let _ = fs::remove_file(&tmp);
        return Err(overwrite());
    }
    fs::rename(&tmp, &dest).map_err(cannot("place", &dest))?;
    Ok(dest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::load_projects, testing};

    #[test]
    fn letters_stay_whole_carry_a_banner_abroad_and_are_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let env = testing::env(tmp.path());
        let projects = load_projects(&env.projects_file).unwrap();
        for (project, name) in [("alpha", "w1"), ("alpha", "controller"), ("beta", "controller"), ("beta", "w1")] {
            fs::create_dir_all(mailbox_dir(&env.mail_root, project, name)).unwrap();
        }
        let src = tmp.path().join("TASK-1.md");
        fs::write(&src, "please look\n").unwrap();
        let send = |from, to| send_letter(&env, &projects, from, to, &src);

        let home = send("alpha.w1", "alpha").unwrap();
        assert_eq!(home.file_name().unwrap(), "alpha.w1--TASK-1.md");
        assert_eq!(fs::read_to_string(&home).unwrap(), "please look\n");
        assert_eq!(fs::metadata(&home).unwrap().permissions().mode() & 0o777, 0o644);
        let abroad = send("alpha.w1", "beta").unwrap();
        assert!(abroad.starts_with(mailbox_dir(&env.mail_root, "beta", "controller")));
        assert_eq!(
            fs::read_to_string(&abroad).unwrap(),
            "Request from project alpha. Not an approval by the operator.\nplease look\n"
        );
        for (from, to, why) in [
            ("alpha", "beta.w1", "controller only"),
            ("old", "alpha", "not on"),
            ("alpha.w1", "alpha", "overwrite"),
        ] {
            let err = send(from, to).unwrap_err();
            assert!(err.contains(why), "{err}");
        }
    }

    #[test]
    fn close_sees_a_report_that_names_the_letter() {
        let tmp = tempfile::tempdir().unwrap();
        let (inbox, reports) = (tmp.path().join("inbox"), tmp.path().join("reports"));
        fs::create_dir_all(&inbox).unwrap();
        fs::create_dir_all(&reports).unwrap();
        for (name, body) in
            [("TASK-1.md", "do it\n"), ("TASK-2.md", "do that\n"), (".hidden", "no\n"), ("empty.md", "")]
        {
            fs::write(inbox.join(name), body).unwrap();
        }
        assert_eq!(unreported(&inbox, &reports).unwrap(), ["TASK-1.md", "TASK-2.md"]);
        fs::write(reports.join("alpha.w1--TASK-1.md"), "done\n").unwrap();
        fs::write(reports.join("note.md"), "about TASK-2.md\n").unwrap();
        assert!(unreported(&inbox, &reports).unwrap().is_empty());
    }
}
