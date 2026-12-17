//! Send Event (57) on Windows, script-steps.md 12.3. Resolve one file,
//! show the user exactly what would open or print, then give the path to
//! Windows as a file. Never interpret the database's text as a command.

use std::path::{Component, Path, PathBuf, Prefix};

use winsafe::{co, CoInitializeEx, RegistryValue, ShellExecuteEx, HKEY, SHELLEXECUTEINFO};

use super::{files, Arg, ErrorCode, HostError, HostResult, StepCall, WorkerHost};

enum Action {
    Open,
    Print,
}

impl WorkerHost<'_> {
    pub(super) fn send_event(&mut self, call: &StepCall<'_>) -> HostResult {
        let step = call.step;
        if step.number(0) != Some(i64::from(u32::from_be_bytes(*b"aevt")))
            || step.number(2).unwrap_or(0) != 0
            || step.number(4).unwrap_or(0) != 0
            || step.number(6).is_some()
            || step.text(0).is_some_and(|name| !name.is_empty())
        {
            return Err(HostError::Unsupported);
        }
        let action = match step
            .number(1)
            .and_then(|n| u32::try_from(n).ok())
            .map(u32::to_be_bytes)
        {
            Some(id) if &id == b"odoc" => Action::Open,
            Some(id) if &id == b"pdoc" => {
                self.require_options(true, false)?;
                Action::Print
            }
            _ => return Err(HostError::Unsupported),
        };
        let foreground = match step.number(5) {
            Some(0) => false,
            Some(1) => true,
            _ => return Err(HostError::Unsupported),
        };
        let path = match step.number(3) {
            Some(0) => {
                let Some(Arg::Text(list)) = call.arg("Source") else {
                    return Err(HostError::Unsupported);
                };
                let paths = list.lines().map(str::to_owned).collect::<Vec<_>>();
                let documents = &self.s.file.data_files.folders.documents;
                files::candidates(&paths, documents)?
                    .into_iter()
                    .find(|p| local_file(p) && p.is_file())
                    .ok_or(ErrorCode::FILE_MISSING)?
            }
            Some(1) => {
                let value = call
                    .args
                    .iter()
                    .find_map(|a| match &a.value {
                        Arg::Value(value) if a.parameter == "Source" => value.as_text(),
                        _ => None,
                    })
                    .ok_or(HostError::Unsupported)?;
                text_path(value.as_str())?
            }
            Some(2) => text_path(&step.text(7).ok_or(HostError::Unsupported)?)?,
            _ => return Err(HostError::Unsupported),
        };
        let file = path.to_str().ok_or(HostError::Unsupported)?;
        if file.chars().any(char::is_control) || !local_file(&path) {
            return Err(HostError::Unsupported);
        }
        if !path.is_file() {
            return Err(ErrorCode::FILE_MISSING.into());
        }
        let (verb, label) = match action {
            Action::Open => ("open", "Open"),
            Action::Print => ("print", "Print"),
        };
        // A startup script can reach this step. Even with error capture
        // on, require an affirmative choice before invoking another app.
        self.confirm_with(
            "Send Event",
            format!("{label} this file with its Windows application?\n\n{file}"),
            label,
            false,
        )?;
        let class = association(&path).ok_or(HostError::Unsupported)?;
        let _com = CoInitializeEx(co::COINIT::APARTMENTTHREADED | co::COINIT::DISABLE_OLE1DDE)
            .map_err(|_| HostError::Unsupported)?;
        ShellExecuteEx(&SHELLEXECUTEINFO {
            class: Some(&class),
            verb: Some(verb),
            file,
            mask: co::SEE_MASK::NOASYNC | co::SEE_MASK::FLAG_NO_UI,
            show: if foreground {
                co::SW::SHOWNORMAL
            } else {
                co::SW::SHOWNOACTIVATE
            },
            ..Default::default()
        })
        .map_err(|err| match err {
            co::ERROR::FILE_NOT_FOUND | co::ERROR::PATH_NOT_FOUND => ErrorCode::FILE_MISSING.into(),
            co::ERROR::CANCELLED => ErrorCode::CANCELED.into(),
            _ => HostError::Unsupported,
        })
    }
}

fn local_file(path: &Path) -> bool {
    path.is_absolute()
        && matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
}

// On Pro an unquoted space in a Text source breaks the file name. Do
// not try launching a shorter prefix or forwarding the rest as arguments.
fn text_path(text: &str) -> HostResult<PathBuf> {
    let path = match text.strip_prefix('"') {
        Some(quoted) => quoted.strip_suffix('"').ok_or(HostError::Unsupported)?,
        None if text.contains(char::is_whitespace) => return Err(ErrorCode::FILE_MISSING.into()),
        None => text,
    };
    if path.contains('"') || !local_file(Path::new(path)) {
        return Err(HostError::Unsupported);
    }
    Ok(files::native_target(path)?)
}

// ShellExecuteEx can report success after opening just the app chooser.
// With an explicit class, a missing handler fails with ERROR_NO_ASSOCIATION.
fn association(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?;
    if ext.is_empty() {
        return None;
    }
    let choice =
        format!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\.{ext}\UserChoice");
    let key =
        match HKEY::CURRENT_USER.RegGetValue(Some(&choice), Some("ProgId"), co::RRF::RT_REG_SZ) {
            Err(co::ERROR::FILE_NOT_FOUND | co::ERROR::PATH_NOT_FOUND) => {
                HKEY::CLASSES_ROOT.RegGetValue(Some(&format!(".{ext}")), None, co::RRF::RT_REG_SZ)
            }
            result => result,
        };
    match key {
        Ok(RegistryValue::Sz(id)) if !id.is_empty() && !id.contains(['\\', '/', '\0']) => Some(id),
        _ => None,
    }
}
