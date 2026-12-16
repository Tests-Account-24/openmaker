//! Windows Send Mail with dialog. ShellExecuteEx can succeed just by
//! opening the app chooser, or the account setup of a packaged app.
//! Resolve the user's explicit mailto command and wait for its result
//! through the same handoff as on the other desktops.

use std::path::Path;

use winsafe::{co, CommandLineToArgv, RegistryValue, HKEY};

const CHOICE: &str =
    r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\mailto\UserChoice";
const UNSUPPORTED: &str = "The default mail client has no supported command for opening a draft.";

pub(super) fn mail_argv(url: &str) -> Result<Vec<String>, String> {
    let class =
        match HKEY::CURRENT_USER.RegGetValue(Some(CHOICE), Some("ProgId"), co::RRF::RT_REG_SZ) {
            Ok(RegistryValue::Sz(id)) if !id.is_empty() && !id.contains(['\\', '/', '\0']) => id,
            _ => return Err("No default mail client was found for mailto: links.".into()),
        };
    let key = format!(r"{class}\shell\open\command");
    // A delegate or a DDE conversation can replace the open command
    // even when there is a default value alongside it.
    if !matches!(
        HKEY::CLASSES_ROOT.RegGetValue(Some(&key), Some("DelegateExecute"), co::RRF::RT_ANY),
        Err(co::ERROR::FILE_NOT_FOUND)
    ) || !matches!(
        HKEY::CLASSES_ROOT.RegOpenKeyEx(
            Some(&format!(r"{class}\shell\open\ddeexec")),
            co::REG_OPTION::NoValue,
            co::KEY::QUERY_VALUE,
        ),
        Err(co::ERROR::FILE_NOT_FOUND)
    ) {
        return Err(UNSUPPORTED.into());
    }
    let types = co::RRF::RT_REG_SZ | co::RRF::RT_REG_EXPAND_SZ;
    let command = match HKEY::CLASSES_ROOT.RegGetValue(Some(&key), None, types) {
        Ok(RegistryValue::Sz(command)) => command,
        _ => return Err(UNSUPPORTED.into()),
    };
    argv(&command, url).ok_or_else(|| UNSUPPORTED.into())
}

// Parse the registered command before substituting the URL. Its percent
// escapes and the separators between fields belong to one argument.
fn argv(command: &str, url: &str) -> Option<Vec<String>> {
    // winsafe passes a null pointer to CommandLineToArgvW for an empty string.
    if command.trim().is_empty() {
        return None;
    }
    let mut args = CommandLineToArgv(command).ok()?;
    let (program, options) = args.split_first_mut()?;
    let path = Path::new(program);
    if !path.is_absolute()
        || !path.extension()?.eq_ignore_ascii_case("exe")
        || program.contains('%')
        || matches!(
            path.file_stem()?.to_str()?.to_ascii_lowercase().as_str(),
            "cmd" | "powershell" | "pwsh" | "rundll32" | "explorer" | "wscript" | "cscript"
        )
    {
        return None;
    }
    let mut found = false;
    for arg in options {
        match arg.as_str() {
            "%1" | "%L" | "%l" if !found => {
                *arg = url.to_owned();
                found = true;
            }
            other if other.contains('%') => return None,
            _ => {}
        }
    }
    found.then_some(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_draft_replaces_one_argument_of_the_registered_command() {
        let url = "mailto:pat@example.com?subject=a%20b&body=c%0D%0Ad";
        let command = r#""C:\Program Files\Mail\mail.exe" -osint -compose "%1""#;
        assert_eq!(
            argv(command, url).unwrap(),
            [r"C:\Program Files\Mail\mail.exe", "-osint", "-compose", url]
        );
        assert!(argv("", url).is_none());
        assert!(argv(" \t", url).is_none());
        // A launcher which never receives the draft could still exit zero.
        assert!(argv(r"C:\Mail\mail.exe -compose", url).is_none());
        assert!(argv(r"C:\Mail\mail.exe %1 %2", url).is_none());
        assert!(argv(r"mail.exe %1", url).is_none());
        assert!(argv(r"C:\Windows\System32\cmd.exe /c start %1", url).is_none());
    }
}
