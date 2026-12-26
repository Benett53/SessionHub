//! Environment for programs started by the app.
//!
//! The AppImage launcher and the WebKit workaround change variables for this
//! process. Shells and viewers started from here must not inherit them, or
//! they load libraries and data from inside the AppImage.

use std::ffi::{OsStr, OsString};
use std::sync::atomic::{AtomicBool, Ordering};

static SET_DMABUF: AtomicBool = AtomicBool::new(false);

/// Note that the app itself set WEBKIT_DISABLE_DMABUF_RENDERER.
#[cfg(target_os = "linux")]
pub fn dmabuf_was_set() {
    SET_DMABUF.store(true, Ordering::Relaxed);
}

/// Variables to change for a child process; `None` removes one.
pub fn changes() -> Vec<(OsString, Option<OsString>)> {
    if !cfg!(target_os = "linux") {
        return Vec::new();
    }
    diff(std::env::vars_os(), SET_DMABUF.load(Ordering::Relaxed))
}

fn diff(vars: impl Iterator<Item = (OsString, OsString)>, set_dmabuf: bool) -> Vec<(OsString, Option<OsString>)> {
    let vars: Vec<_> = vars.collect();
    let get = |name: &str| vars.iter().find(|(k, _)| k == name).map(|(_, v)| v);
    // Only inside an AppImage: both are set by its runtime and launcher.
    let appdir = get("APPDIR")
        .filter(|d| !d.is_empty() && get("APPIMAGE").is_some())
        .and_then(|d| d.to_str());
    let mut out = Vec::new();
    for (name, value) in &vars {
        if set_dmabuf && name == "WEBKIT_DISABLE_DMABUF_RENDERER" {
            out.push((name.clone(), None));
            continue;
        }
        let Some(appdir) = appdir else { continue };
        if ["APPDIR", "APPIMAGE", "ARGV0", "OWD", "GTK_THEME"]
            .iter()
            .any(|n| name == OsStr::new(n))
        {
            out.push((name.clone(), None));
            continue;
        }
        let Some(value) = value.to_str() else { continue };
        if !value.contains(appdir) {
            continue;
        }
        let kept: Vec<&str> = value
            .split(':')
            .filter(|p| !p.is_empty() && !p.starts_with(appdir))
            .collect();
        let kept = (!kept.is_empty()).then(|| OsString::from(kept.join(":")));
        out.push((name.clone(), kept));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(vars: &[(&str, &str)], set_dmabuf: bool) -> Vec<(String, Option<String>)> {
        let vars = vars.iter().map(|(k, v)| (k.into(), v.into()));
        diff(vars, set_dmabuf)
            .into_iter()
            .map(|(k, v)| {
                let text = |s: OsString| s.into_string().unwrap();
                (text(k), v.map(text))
            })
            .collect()
    }

    #[test]
    fn appimage_variables_are_undone() {
        let out = run(
            &[
                ("APPDIR", "/tmp/.mount_x"),
                ("APPIMAGE", "/home/u/App.AppImage"),
                ("GIO_MODULE_DIR", "/tmp/.mount_x//usr/lib/gio/modules"),
                ("XDG_DATA_DIRS", "/tmp/.mount_x/usr/share:/usr/share:"),
                ("HOME", "/home/u"),
                ("WEBKIT_DISABLE_DMABUF_RENDERER", "1"),
            ],
            true,
        );
        let want = |k: &str, v: Option<&str>| (k.to_string(), v.map(str::to_string));
        assert_eq!(
            out,
            [
                want("APPDIR", None),
                want("APPIMAGE", None),
                want("GIO_MODULE_DIR", None),
                want("XDG_DATA_DIRS", Some("/usr/share")),
                want("WEBKIT_DISABLE_DMABUF_RENDERER", None),
            ]
        );
    }

    #[test]
    fn own_variables_stay() {
        let vars = [("GTK_THEME", "Breeze"), ("WEBKIT_DISABLE_DMABUF_RENDERER", "1")];
        assert_eq!(run(&vars, false), []);
    }
}
