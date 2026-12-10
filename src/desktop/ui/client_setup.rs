use std::{fs, os::unix::fs::MetadataExt, path::Path};

use gtk4::{self as gtk, glib, prelude::*};

use super::label;
use crate::desktop::bridge::validate_runtime_directory;

const UNAVAILABLE: &str = "The running executable has no usable registration path. Reopen the panel from the installed app or a stable build directory, then try again.";

const RUNTIME_UNAVAILABLE: &str = "The panel needs a private XDG_RUNTIME_DIR to register this client. Reopen the panel from the same graphical login that will run the client.";

#[derive(Clone, Copy)]
enum Client {
    Codex,
    ClaudeCode,
}

impl Client {
    fn selected(selector: &gtk::DropDown) -> Self {
        match selector.selected() {
            1 => Self::ClaudeCode,
            _ => Self::Codex,
        }
    }

    fn command(
        self,
        executable: &Path,
        running: &Path,
        runtime: &Path,
    ) -> Result<String, &'static str> {
        let path = executable.to_str().ok_or(UNAVAILABLE)?;
        if !executable.is_absolute() || path.chars().any(char::is_control) {
            return Err(UNAVAILABLE);
        }
        let file = fs::metadata(executable).map_err(|_| UNAVAILABLE)?;
        let running = fs::metadata(running).map_err(|_| UNAVAILABLE)?;
        if !file.is_file()
            || file.mode() & 0o111 == 0
            || (file.dev(), file.ino()) != (running.dev(), running.ino())
        {
            return Err(UNAVAILABLE);
        }
        validate_runtime_directory(runtime).map_err(|_| RUNTIME_UNAVAILABLE)?;
        let runtime = runtime
            .to_str()
            .filter(|s| !s.chars().any(char::is_control))
            .ok_or(RUNTIME_UNAVAILABLE)?;
        let assignment = glib::shell_quote(format!("XDG_RUNTIME_DIR={runtime}"))
            .into_string()
            .map_err(|_| RUNTIME_UNAVAILABLE)?;
        let quoted = glib::shell_quote(path)
            .into_string()
            .map_err(|_| UNAVAILABLE)?;
        let add = match self {
            Self::Codex => format!("codex mcp add --env {assignment} linux-desktop --"),
            Self::ClaudeCode => format!(
                "claude mcp add --env {assignment} --transport stdio --scope local linux-desktop --"
            ),
        };
        Ok(format!("{add} {quoted} --desktop-mcp"))
    }

    fn current_command(self) -> Result<String, &'static str> {
        let runtime = std::env::var_os("XDG_RUNTIME_DIR").ok_or(RUNTIME_UNAVAILABLE)?;
        self.command(
            &std::env::current_exe().map_err(|_| UNAVAILABLE)?,
            Path::new("/proc/self/exe"),
            Path::new(&runtime),
        )
    }
}

pub(super) fn section() -> gtk::Expander {
    let section = gtk::Expander::with_mnemonic("Connect an _MCP client");
    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.set_margin_top(6);
    let picker = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let selector = gtk::DropDown::from_strings(&["Codex", "Claude Code"]);
    let name = gtk::Label::with_mnemonic("_Client");
    name.set_mnemonic_widget(Some(&selector));
    picker.append(&name);
    picker.append(&selector);
    content.append(&picker);
    let instruction = label("");
    content.append(&instruction);
    let command = label("");
    command.set_selectable(true);
    command.set_max_width_chars(40);
    command.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    command.add_css_class("monospace");
    content.append(&command);
    let copy = gtk::Button::with_mnemonic("Co_py command");
    copy.set_halign(gtk::Align::Start);
    content.append(&copy);
    let feedback = label("");
    feedback.set_accessible_role(gtk::AccessibleRole::Status);
    feedback.set_visible(false);
    content.append(&feedback);
    content.append(&label("Open a new client session and ask it to call desktop_status. With this panel open and sharing off, look for sharing_inactive. To try a screenshot, open the input test window and share its display with input unchecked."));
    section.set_child(Some(&content));

    let update = {
        let command = command.clone();
        let copy = copy.clone();
        let feedback = feedback.clone();
        move |selector: &gtk::DropDown| {
            let client = Client::selected(selector);
            instruction.set_text(match client {
                Client::Codex => "Run this command in a terminal to register this panel’s adapter with Codex.",
                Client::ClaudeCode => "Open a terminal in your Claude Code project and run this command. The registration applies to that project.",
            });
            let registration = client.current_command();
            copy.set_sensitive(registration.is_ok());
            command.set_text(registration.as_deref().unwrap_or_else(|message| message));
            feedback.set_visible(false);
        }
    };
    selector.connect_selected_notify(update.clone());
    let active_selector = selector.clone();
    section.connect_expanded_notify(move |section| {
        if section.is_expanded() {
            update(&active_selector);
        }
    });
    let selector = selector.downgrade();
    copy.connect_clicked(move |button| {
        let Some(selector) = selector.upgrade() else {
            return;
        };
        // Recheck the executable in case installation or an upgrade replaced it
        // while this panel was open.
        let current = match Client::selected(&selector).current_command() {
            Ok(command) => command,
            Err(message) => {
                command.set_text(message);
                button.set_sensitive(false);
                feedback.set_visible(false);
                return;
            }
        };
        command.set_text(&current);
        let provider = gtk::gdk::ContentProvider::for_value(&current.to_value());
        let message = if button.clipboard().set_content(Some(&provider)).is_ok() {
            "Command copied. Paste it into your terminal to register the client."
        } else {
            "Clipboard unavailable. Select the command above and copy it manually."
        };
        feedback.set_text(message);
        feedback.set_visible(true);
    });
    section
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        ffi::OsStr,
        os::unix::{ffi::OsStrExt, fs::PermissionsExt},
        process::Command,
    };

    #[test]
    #[ignore = "requires a private Xvfb display and its clipboard"]
    fn client_setup_copies_both_commands_on_virtual_display() {
        let display = std::env::var("DESKTOP_MCP_XVFB_DISPLAY").expect("Use the Xvfb test display");
        assert!(!display.is_empty() && std::env::var("DISPLAY").as_deref() == Ok(&display));
        gtk::init().unwrap();

        fn find<T: IsA<gtk::Widget>>(root: &gtk::Widget, matches: fn(&T) -> bool) -> Option<T> {
            if let Some(widget) = root.downcast_ref::<T>().filter(|widget| matches(widget)) {
                return Some(widget.clone());
            }
            let mut child = root.first_child();
            while let Some(widget) = child {
                if let Some(found) = find(&widget, matches) {
                    return Some(found);
                }
                child = widget.next_sibling();
            }
            None
        }

        let window = gtk::Window::new();
        let section = section();
        window.set_child(Some(&section));
        window.present();
        assert!(!section.is_expanded());
        section.set_expanded(true);
        let root = section.child().unwrap();
        let selector: gtk::DropDown = find(&root, |_| true).unwrap();
        let command = find(&root, gtk::Label::is_selectable).unwrap();
        let copy: gtk::Button = find(&root, |button: &gtk::Button| {
            button.label().is_some_and(|text| text.contains("command"))
        })
        .unwrap();
        let feedback: gtk::Label = find(&root, |label: &gtk::Label| {
            label.accessible_role() == gtk::AccessibleRole::Status
        })
        .unwrap();
        for (index, client) in [(0, Client::Codex), (1, Client::ClaudeCode)] {
            selector.set_selected(index);
            let expected = client.current_command().unwrap();
            assert!(expected.contains("--env "));
            assert!(expected.contains("XDG_RUNTIME_DIR="));
            assert_eq!(command.text().as_str(), expected);
            assert!(!feedback.is_visible());
            assert!(copy.is_sensitive());
            copy.emit_clicked();
            let text = glib::MainContext::default()
                .block_on(copy.clipboard().read_text_future())
                .unwrap()
                .unwrap();
            assert_eq!(text.as_str(), expected);
            assert!(feedback.is_visible() && feedback.text().contains("Command copied"));
        }
        window.close();
    }

    #[test]
    fn both_registrations_pass_the_source_path_as_one_literal_shell_argument() {
        let base = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&base).unwrap();
        let exe = base.join("local build's `echo` $(echo misplaced) 'mcp'");
        fs::write(&exe, "").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        let runtime = base.join("runtime dir's `echo` $(echo misplaced) =ok");
        fs::create_dir(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let assignment = format!("XDG_RUNTIME_DIR={}", runtime.to_str().unwrap());
        for (client, args) in [
            (
                Client::Codex,
                vec![
                    "codex",
                    "mcp",
                    "add",
                    "--env",
                    &assignment,
                    "linux-desktop",
                    "--",
                ],
            ),
            (
                Client::ClaudeCode,
                vec![
                    "claude",
                    "mcp",
                    "add",
                    "--env",
                    &assignment,
                    "--transport",
                    "stdio",
                    "--scope",
                    "local",
                    "linux-desktop",
                    "--",
                ],
            ),
        ] {
            let command = client.command(&exe, &exe, &runtime).unwrap();
            let shell = Command::new("sh")
                .args(["-c", &format!("set -- {command}\nprintf '%s\\0' \"$@\"")])
                .output()
                .unwrap();
            assert!(shell.status.success());
            let actual: Vec<_> = shell
                .stdout
                .strip_suffix(&[0])
                .unwrap()
                .split(|byte| *byte == 0)
                .collect();
            let expected: Vec<_> = args
                .into_iter()
                .map(OsStr::new)
                .chain([exe.as_os_str(), OsStr::new("--desktop-mcp")])
                .map(OsStrExt::as_bytes)
                .collect();
            assert_eq!(actual, expected);
        }
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            Client::Codex.command(&exe, &exe, &runtime),
            Err(RUNTIME_UNAVAILABLE)
        );
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            Client::ClaudeCode.command(&exe, &exe, Path::new("relative")),
            Err(RUNTIME_UNAVAILABLE)
        );
        let running = base.join("still-running");
        fs::hard_link(&exe, &running).unwrap();
        fs::remove_file(&exe).unwrap();
        assert!(Client::Codex.command(&exe, &running, &runtime).is_err());
        fs::write(&exe, "").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(Client::Codex.command(&exe, &running, &runtime).is_err());
        fs::remove_dir_all(base).unwrap();
    }
}
