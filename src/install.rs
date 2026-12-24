//! Per-user installation: binary, autostart entry and Cinnamon shortcut. Never needs root.

use std::fs;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};

const SCHEMA: &str = "org.cinnamon.desktop.keybindings";
const DIR: &str = "/org/cinnamon/desktop/keybindings/custom-keybindings";
const SHORTCUT: &str = "<Super>v";
const NAME: &str = "Clippy history";

fn home() -> Result<PathBuf> {
    Ok(PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?))
}

fn binary() -> Result<PathBuf> {
    Ok(home()?.join(".local/bin/clippy-history"))
}

fn autostart() -> Result<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    Ok(config.map_or_else(|| home().map(|h| h.join(".config")), Ok)?.join("autostart/clippy-history.desktop"))
}

pub fn install() -> Result<()> {
    let bin = binary()?;
    let exe = std::env::current_exe()?;
    if exe != bin {
        fs::create_dir_all(bin.parent().context("no parent directory")?)?;
        // Copy then rename: a running daemon keeps its old file instead of failing with "text file busy".
        let tmp = bin.with_extension("new");
        fs::copy(&exe, &tmp)?;
        fs::rename(&tmp, &bin)?;
    }
    println!("Installed {}", bin.display());

    let entry = autostart()?;
    fs::create_dir_all(entry.parent().context("no parent directory")?)?;
    fs::write(
        &entry,
        format!(
            "[Desktop Entry]\nType=Application\nName=Clippy history\nComment=Clipboard history\n\
             Exec=\"{}\" daemon\nNoDisplay=true\n",
            bin.display()
        ),
    )?;
    println!("Autostart: {}", entry.display());

    let command = format!("{} toggle", bin.display());
    if on_cinnamon() {
        add_shortcut(&command)?;
    } else {
        println!("Bind this command to Super+V in your desktop's keyboard settings:\n  {command}");
    }

    crate::app::stop()?;
    // Started in its own process group, so closing this terminal does not stop it.
    Command::new(&bin)
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()?;
    println!("Daemon started.");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    if on_cinnamon() {
        let names = custom_list()?;
        let (ours, rest): (Vec<_>, Vec<_>) = names.into_iter().partition(|n| is_ours(n));
        if !ours.is_empty() {
            set_custom_list(&rest)?;
            for name in ours {
                gsettings(&["reset-recursively", &path_schema(&name)])?;
            }
        }
    }
    for path in [autostart()?, binary()?] {
        if path.exists() {
            fs::remove_file(&path)?;
            println!("Removed {}", path.display());
        }
    }
    crate::app::stop()?;
    println!("Daemon stopped. History is kept in ~/.local/share/clippy-history");
    Ok(())
}

fn on_cinnamon() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|d| d.to_lowercase().contains("cinnamon"))
}

fn gsettings(args: &[&str]) -> Result<String> {
    let out = Command::new("gsettings").args(args).output().context("running gsettings")?;
    if !out.status.success() {
        bail!("gsettings {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn path_schema(name: &str) -> String {
    format!("{SCHEMA}.custom-keybinding:{DIR}/{name}/")
}

fn is_ours(name: &str) -> bool {
    gsettings(&["get", &path_schema(name), "name"]).is_ok_and(|n| n == format!("'{NAME}'"))
}

/// Parses gsettings output such as `['custom0', 'custom1']` or `@as []`.
fn parse_list(s: &str) -> Vec<String> {
    s.split('\'').skip(1).step_by(2).map(str::to_owned).collect()
}

fn custom_list() -> Result<Vec<String>> {
    Ok(parse_list(&gsettings(&["get", SCHEMA, "custom-list"])?))
}

fn set_custom_list(names: &[String]) -> Result<()> {
    let quoted: Vec<String> = names.iter().map(|n| format!("'{n}'")).collect();
    gsettings(&["set", SCHEMA, "custom-list", &format!("[{}]", quoted.join(", "))])?;
    Ok(())
}

fn add_shortcut(command: &str) -> Result<()> {
    let mut names = custom_list()?;
    let existing = names.iter().find(|n| is_ours(n)).cloned();
    let name = existing.clone().unwrap_or_else(|| {
        (0..).map(|i| format!("custom{i}")).find(|n| !names.contains(n)).expect("unbounded range")
    });
    let schema = path_schema(&name);
    gsettings(&["set", &schema, "name", NAME])?;
    gsettings(&["set", &schema, "command", command])?;
    if existing.is_none() {
        gsettings(&["set", &schema, "binding", &format!("['{SHORTCUT}']")])?;
        names.push(name);
        set_custom_list(&names)?;
    }
    println!("Shortcut: Super+V (change it in System Settings > Keyboard > Shortcuts)");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::parse_list;

    #[test]
    fn parses_gsettings_lists() {
        assert!(parse_list("@as []").is_empty());
        assert_eq!(parse_list("['custom0', 'custom1']"), ["custom0", "custom1"]);
    }
}
