//! Import sessions from mRemoteNG, PuTTY, OpenSSH config and SessionHub JSON.

use std::collections::HashMap;
use std::path::Path;

use anyhow::{bail, Context, Result};
use quick_xml::events::{BytesStart, Event};
use quick_xml::XmlVersion;
use serde::Serialize;

use crate::model::{FlowControl, Folder, Parity, Protocol, Session, SessionStore};

#[derive(Serialize, Default, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub sessions: usize,
    pub folders: usize,
    pub skipped: usize,
    pub duplicates: usize,
    pub warnings: Vec<String>,
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// The session already in the store that `s` would be a copy of.
fn duplicate_of<'a>(store: &'a SessionStore, s: &Session) -> Option<&'a Session> {
    store.sessions.iter().find(|e| {
        e.protocol == s.protocol
            && e.name == s.name
            && e.host.eq_ignore_ascii_case(&s.host)
            && e.effective_port() == s.effective_port()
            && e.username == s.username
            && e.serial_port == s.serial_port
    })
}

/// Adds sessions/folders, skipping sessions that already exist.
fn merge(store: &mut SessionStore, mut folders: Vec<Folder>, sessions: Vec<Session>, report: &mut ImportReport) {
    // Ids of skipped sessions, and the ids of the ones that stand for them.
    let mut existing: HashMap<String, String> = HashMap::new();
    let first_new = store.sessions.len();
    for s in sessions {
        if let Some(found) = duplicate_of(store, &s) {
            existing.insert(s.id, found.id.clone());
            report.duplicates += 1;
        } else {
            store.sessions.push(s);
            report.sessions += 1;
        }
    }
    // A jump host that was skipped must still be used.
    let relink = |jump: &mut Option<String>| {
        if let Some(id) = jump.as_ref().and_then(|j| existing.get(j)) {
            *jump = Some(id.clone());
        }
    };
    store.sessions[first_new..]
        .iter_mut()
        .for_each(|s| relink(&mut s.jump_host));
    folders.iter_mut().for_each(|f| relink(&mut f.jump_host));
    // Only keep folders that (transitively) contain something new.
    let tree = SessionStore {
        folders: folders.clone(),
        ..Default::default()
    };
    let used: Vec<String> = folders
        .iter()
        .filter(|f| {
            let sub = tree.folder_subtree(&f.id);
            store
                .sessions
                .iter()
                .any(|s| s.folder.as_ref().is_some_and(|p| sub.contains(p)))
        })
        .map(|f| f.id.clone())
        .collect();
    for f in folders {
        if used.contains(&f.id) {
            store.folders.push(f);
            report.folders += 1;
        }
    }
}

fn root_folder(name: &str) -> Folder {
    Folder {
        id: new_id(),
        name: name.into(),
        parent: None,
        expanded: true,
        ..Default::default()
    }
}

// ------------------------------------------------------------ mRemoteNG ----

fn attrs(e: &BytesStart) -> HashMap<String, String> {
    e.attributes()
        .flatten()
        .filter_map(|a| {
            let key = String::from_utf8_lossy(a.key.as_ref()).to_string();
            let val = a.normalized_value(XmlVersion::Implicit1_0).ok()?.to_string();
            Some((key, val))
        })
        .collect()
}

pub fn import_mremoteng(store: &mut SessionStore, path: &Path) -> Result<ImportReport> {
    let xml = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut reader = quick_xml::Reader::from_str(&xml);
    reader.config_mut().trim_text(true);

    let mut report = ImportReport::default();
    let root = root_folder("mRemoteNG");
    let mut folders = vec![root.clone()];
    let mut sessions = Vec::new();
    // For every open <Node>: the folder id it opened (if it is a container).
    let mut stack: Vec<Option<String>> = Vec::new();
    let mut saw_root = false;

    loop {
        let ev = reader.read_event().context("invalid mRemoteNG XML")?;
        let (e, is_start) = match &ev {
            Event::Start(e) => (e, true),
            Event::Empty(e) => (e, false),
            Event::End(e) => {
                if e.local_name().as_ref() == b"Node" {
                    stack.pop();
                }
                continue;
            }
            Event::Eof => break,
            _ => continue,
        };
        let name = e.local_name();
        if name.as_ref() == b"Connections" {
            saw_root = true;
            let a = attrs(e);
            if a.get("FullFileEncryption")
                .is_some_and(|v| v.eq_ignore_ascii_case("true"))
            {
                bail!("this mRemoteNG file is fully encrypted - in mRemoteNG disable 'Encrypt complete connection file' (Options > Security) and save again");
            }
            continue;
        }
        if name.as_ref() != b"Node" {
            continue;
        }
        let a = attrs(e);
        let parent = stack.iter().rev().find_map(|x| x.clone()).unwrap_or(root.id.clone());
        let get = |k: &str| a.get(k).cloned().unwrap_or_default();
        let opened = if get("Type").eq_ignore_ascii_case("Container") {
            // Container credentials become inheritable folder defaults.
            let f = Folder {
                id: new_id(),
                name: get("Name"),
                parent: Some(parent),
                expanded: false,
                username: get("Username"),
                notes: get("Descr"),
                ..Default::default()
            };
            let id = f.id.clone();
            folders.push(f);
            Some(id)
        } else {
            let protocol = match get("Protocol").to_ascii_uppercase().as_str() {
                "SSH1" | "SSH2" => Some(Protocol::Ssh),
                "TELNET" => Some(Protocol::Telnet),
                "RAW" => Some(Protocol::Raw),
                "RDP" => Some(Protocol::Rdp),
                "VNC" => Some(Protocol::Vnc),
                _ => None,
            };
            match protocol {
                Some(protocol) => {
                    let port: u16 = get("Port").parse().unwrap_or(0);
                    let mut s = Session {
                        id: new_id(),
                        name: get("Name"),
                        folder: Some(parent),
                        protocol,
                        host: get("Hostname"),
                        port: if port == protocol.default_port() { 0 } else { port },
                        username: get("Username"),
                        notes: get("Descr"),
                        ..Default::default()
                    };
                    let domain = get("Domain");
                    if protocol == Protocol::Rdp && !domain.is_empty() && !s.username.is_empty() {
                        s.username = format!("{domain}\\{}", s.username);
                    }
                    // mRemoteNG "inherit from parent" -> leave empty, SessionHub inherits too.
                    if get("InheritUsername").eq_ignore_ascii_case("true") {
                        s.username.clear();
                    }
                    sessions.push(s);
                }
                None => report.skipped += 1,
            }
            None
        };
        if is_start {
            stack.push(opened);
        }
    }
    if !saw_root {
        bail!("not an mRemoteNG connection file (confCons.xml)");
    }
    report
        .warnings
        .push("Passwords are encrypted by mRemoteNG and were not imported.".into());
    merge(store, folders, sessions, &mut report);
    Ok(report)
}

// --------------------------------------------------------------- PuTTY ----

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = |c: u8| (c as char).to_digit(16);
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn putty_session(name: &str, v: &HashMap<String, String>, folder: &str, report: &mut ImportReport) -> Option<Session> {
    let get = |k: &str| v.get(k).cloned().unwrap_or_default();
    let num = |k: &str| get(k).parse::<u32>().ok();
    let protocol = match get("Protocol").as_str() {
        "ssh" | "" => Protocol::Ssh,
        "telnet" => Protocol::Telnet,
        "raw" => Protocol::Raw,
        "serial" => Protocol::Serial,
        _ => {
            report.skipped += 1;
            return None;
        }
    };
    let host = get("HostName");
    if host.is_empty() && protocol != Protocol::Serial {
        report.skipped += 1;
        return None;
    }
    let port = num("PortNumber").unwrap_or(0) as u16;
    let key_file = get("PublicKeyFile");
    if key_file.to_ascii_lowercase().ends_with(".ppk") {
        report.warnings.push(format!(
            "'{name}': PuTTY key (.ppk) - convert it with 'puttygen key.ppk -O private-openssh -o key' or load it into an agent"
        ));
    }
    let mut s = Session {
        id: new_id(),
        name: name.to_string(),
        folder: Some(folder.to_string()),
        protocol,
        host,
        port: if port == protocol.default_port() { 0 } else { port },
        username: get("UserName"),
        key_file,
        compression: num("Compression") == Some(1),
        ..Default::default()
    };
    if protocol == Protocol::Serial {
        s.serial_port = get("SerialLine");
        s.baud_rate = num("SerialSpeed").unwrap_or(9600);
        s.data_bits = num("SerialDataBits").unwrap_or(8) as u8;
        s.stop_bits = if num("SerialStopHalfbits") == Some(4) { 2 } else { 1 };
        s.parity = match num("SerialParity") {
            Some(1) => Parity::Odd,
            Some(2) => Parity::Even,
            _ => Parity::None,
        };
        s.flow_control = match num("SerialFlowControl") {
            Some(1) => FlowControl::Software,
            Some(2) => FlowControl::Hardware,
            _ => FlowControl::None,
        };
    }
    Some(s)
}

fn putty_raw_sessions() -> Result<Vec<(String, HashMap<String, String>)>> {
    #[cfg(windows)]
    {
        use winreg::enums::HKEY_CURRENT_USER;
        let hkcu = winreg::RegKey::predef(HKEY_CURRENT_USER);
        let root = hkcu
            .open_subkey(r"Software\SimonTatham\PuTTY\Sessions")
            .context("no PuTTY sessions found in the registry")?;
        let mut out = Vec::new();
        for name in root.enum_keys().flatten() {
            let Ok(key) = root.open_subkey(&name) else { continue };
            let mut map = HashMap::new();
            for (k, v) in key.enum_values().flatten() {
                let val = match v.vtype {
                    winreg::enums::REG_DWORD => key.get_value::<u32, _>(&k).map(|n| n.to_string()).unwrap_or_default(),
                    _ => key.get_value::<String, _>(&k).unwrap_or_default(),
                };
                map.insert(k, val);
            }
            out.push((url_decode(&name), map));
        }
        Ok(out)
    }
    #[cfg(not(windows))]
    {
        let dir = dirs::home_dir()
            .context("no home directory")?
            .join(".putty")
            .join("sessions");
        let rd = std::fs::read_dir(&dir).with_context(|| format!("no PuTTY sessions in {}", dir.display()))?;
        let mut out = Vec::new();
        for e in rd.flatten() {
            let Ok(content) = std::fs::read_to_string(e.path()) else {
                continue;
            };
            let map = content
                .lines()
                .filter_map(|l| l.split_once('='))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            out.push((url_decode(&e.file_name().to_string_lossy()), map));
        }
        Ok(out)
    }
}

pub fn import_putty(store: &mut SessionStore) -> Result<ImportReport> {
    let mut report = ImportReport::default();
    let root = root_folder("PuTTY");
    let mut sessions = Vec::new();
    for (name, values) in putty_raw_sessions()? {
        if name == "Default Settings" {
            continue;
        }
        if let Some(s) = putty_session(&name, &values, &root.id, &mut report) {
            sessions.push(s);
        }
    }
    merge(store, vec![root], sessions, &mut report);
    Ok(report)
}

// --------------------------------------------------------- OpenSSH config ----

pub fn import_ssh_config(store: &mut SessionStore, path: Option<&Path>) -> Result<ImportReport> {
    let default = dirs::home_dir()
        .context("no home directory")?
        .join(".ssh")
        .join("config");
    let path = path.unwrap_or(&default);
    let content = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let mut report = ImportReport::default();
    let root = root_folder("SSH config");

    struct Entry {
        alias: String,
        opts: HashMap<String, String>,
    }
    let mut entries: Vec<Entry> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (key, value) = match line.split_once(|c: char| c.is_whitespace() || c == '=') {
            Some((k, v)) => (
                k.trim().to_ascii_lowercase(),
                v.trim().trim_start_matches('=').trim().trim_matches('"').to_string(),
            ),
            None => continue,
        };
        match key.as_str() {
            "host" => {
                current.clear();
                for alias in value.split_whitespace() {
                    if alias.contains(['*', '?', '!']) {
                        continue;
                    }
                    entries.push(Entry {
                        alias: alias.to_string(),
                        opts: HashMap::new(),
                    });
                    current.push(entries.len() - 1);
                }
            }
            "match" => current.clear(),
            _ => {
                for &i in &current {
                    // First value wins, as in OpenSSH.
                    entries[i].opts.entry(key.clone()).or_insert_with(|| value.clone());
                }
            }
        }
    }

    let mut sessions: Vec<Session> = entries
        .iter()
        .map(|e| {
            let o = |k: &str| e.opts.get(k).cloned().unwrap_or_default();
            let port: u16 = o("port").parse().unwrap_or(0);
            Session {
                id: new_id(),
                name: e.alias.clone(),
                folder: Some(root.id.clone()),
                protocol: Protocol::Ssh,
                host: if o("hostname").is_empty() {
                    e.alias.clone()
                } else {
                    o("hostname")
                },
                port: if port == 22 { 0 } else { port },
                username: o("user"),
                key_file: o("identityfile"),
                compression: o("compression").eq_ignore_ascii_case("yes"),
                ..Default::default()
            }
        })
        .collect();
    // ProxyJump: link to the imported session of the first hop if it exists.
    for (i, e) in entries.iter().enumerate() {
        let Some(pj) = e.opts.get("proxyjump") else { continue };
        if pj.eq_ignore_ascii_case("none") {
            continue;
        }
        let first = pj.split(',').next().unwrap_or_default();
        let alias = first
            .rsplit('@')
            .next()
            .unwrap_or_default()
            .split(':')
            .next()
            .unwrap_or_default();
        match entries.iter().position(|x| x.alias == alias) {
            Some(j) if j != i => sessions[i].jump_host = Some(sessions[j].id.clone()),
            _ => report
                .warnings
                .push(format!("'{}': ProxyJump '{pj}' could not be mapped", e.alias)),
        }
    }
    merge(store, vec![root], sessions, &mut report);
    Ok(report)
}

// ------------------------------------------------------------- JSON ----

/// Import a SessionHub export. Ids are regenerated so an export can be
/// imported into the same installation without collisions.
pub fn import_json(store: &mut SessionStore, path: &Path) -> Result<ImportReport> {
    let data = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let mut incoming: SessionStore = serde_json::from_slice(&data).context("not a SessionHub export")?;
    incoming.repair();
    let mut map: HashMap<String, String> = HashMap::new();
    for f in &incoming.folders {
        map.insert(f.id.clone(), new_id());
    }
    for s in &incoming.sessions {
        map.insert(s.id.clone(), new_id());
    }
    let remap = |o: &Option<String>| o.as_ref().and_then(|x| map.get(x).cloned());
    let folders: Vec<Folder> = incoming
        .folders
        .iter()
        .map(|f| Folder {
            id: map[&f.id].clone(),
            parent: remap(&f.parent),
            jump_host: remap(&f.jump_host),
            color: hex_color(&f.color),
            ..f.clone()
        })
        .collect();
    let sessions: Vec<Session> = incoming
        .sessions
        .iter()
        .map(|s| Session {
            id: map[&s.id].clone(),
            folder: remap(&s.folder),
            jump_host: remap(&s.jump_host),
            save_password: false,
            color: hex_color(&s.color),
            ..s.clone()
        })
        .collect();
    let mut report = ImportReport::default();
    // The file may come from someone else. Point out what would run on this
    // computer or listen on the network as soon as such a session is opened.
    let review: Vec<String> = sessions
        .iter()
        .filter(|s| duplicate_of(store, s).is_none() && acts_locally(s))
        .map(|s| format!("'{}'", s.display_name()))
        .collect();
    if !review.is_empty() {
        let shown = review.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
        let more = match review.len().saturating_sub(5) {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        report.warnings.push(format!(
            "Check before connecting: {shown}{more} start a local program, pass arguments to an external viewer or forward a port to other computers."
        ));
    }
    merge(store, folders, sessions, &mut report);
    Ok(report)
}

/// The color if it is a plain `#rgb`/`#rrggbb` value, else none.
fn hex_color(color: &str) -> String {
    let plain = color
        .strip_prefix('#')
        .is_some_and(|hex| matches!(hex.len(), 3 | 4 | 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit()));
    if plain {
        color.to_string()
    } else {
        String::new()
    }
}

/// Whether opening the session runs something chosen by the session on this
/// computer, or makes a forwarded port reachable from other computers.
fn acts_locally(s: &Session) -> bool {
    let local_program = s.protocol == Protocol::Local && (!s.shell.trim().is_empty() || !s.shell_args.is_empty());
    let viewer_arguments = matches!(s.protocol, Protocol::Rdp | Protocol::Vnc) && !s.extra_args.trim().is_empty();
    let open_forward = s.protocol == Protocol::Ssh
        && s.forwards.iter().any(|f| {
            let bind = f.bind_address.trim();
            !(bind.is_empty() || bind == "localhost" || bind == "::1" || bind.starts_with("127."))
        });
    local_program || viewer_arguments || open_forward
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mremoteng_structure() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?>
<mrng:Connections xmlns:mrng="http://mremoteng.org" Name="Connections" Export="false" EncryptionEngine="AES" FullFileEncryption="false" ConfVersion="2.6">
  <Node Name="Servers" Type="Container" Expanded="true" Descr="" Username="svc">
    <Node Name="web1" Type="Connection" Descr="frontend" Hostname="10.0.0.1" Username="root" Password="xyz" Protocol="SSH2" Port="22" />
    <Node Name="web2" Type="Connection" Hostname="10.0.0.2" Username="x" InheritUsername="True" Protocol="SSH2" Port="22" />
    <Node Name="Windows" Type="Container">
      <Node Name="dc" Type="Connection" Hostname="dc.local" Domain="CORP" Username="admin" Protocol="RDP" Port="3390" />
    </Node>
    <Node Name="web" Type="Connection" Hostname="x" Protocol="HTTP" Port="80" />
  </Node>
  <Node Name="sw" Type="Connection" Hostname="192.168.1.2" Protocol="Telnet" Port="23" />
</mrng:Connections>"#;
        let path = std::env::temp_dir().join(format!("mr-{}.xml", new_id()));
        std::fs::write(&path, xml).unwrap();
        let mut store = SessionStore::default();
        let r = import_mremoteng(&mut store, &path).unwrap();
        assert_eq!(r.sessions, 4);
        assert_eq!(r.skipped, 1);
        let web2 = store.sessions.iter().find(|s| s.name == "web2").unwrap();
        assert_eq!(store.resolve(web2).username, "svc");
        assert_eq!(r.folders, 3);
        let web1 = store.sessions.iter().find(|s| s.name == "web1").unwrap();
        let servers = store.folders.iter().find(|f| f.name == "Servers").unwrap();
        assert_eq!(web1.folder.as_deref(), Some(servers.id.as_str()));
        assert_eq!(web1.port, 0);
        let dc = store.sessions.iter().find(|s| s.name == "dc").unwrap();
        assert_eq!(dc.username, "CORP\\admin");
        assert_eq!(dc.port, 3390);
        let windows = store.folders.iter().find(|f| f.name == "Windows").unwrap();
        assert_eq!(windows.parent.as_deref(), Some(servers.id.as_str()));
        let sw = store.sessions.iter().find(|s| s.name == "sw").unwrap();
        let root = store.folders.iter().find(|f| f.name == "mRemoteNG").unwrap();
        assert_eq!(sw.folder.as_deref(), Some(root.id.as_str()));

        // Re-import: everything is a duplicate, no new folders.
        let r2 = import_mremoteng(&mut store, &path).unwrap();
        assert_eq!(r2.sessions, 0);
        assert_eq!(r2.duplicates, 4);
        assert_eq!(r2.folders, 0);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn json_keeps_the_jump_host_of_a_folder() {
        let export = r#"{
            "folders": [{ "id": "f1", "name": "Behind the bastion", "jumpHost": "s1" }],
            "sessions": [
                { "id": "s1", "name": "bastion", "host": "bastion.example" },
                { "id": "s2", "name": "db", "host": "10.0.0.5", "folder": "f1", "savePassword": true }
            ]
        }"#;
        let path = std::env::temp_dir().join(format!("export-{}.json", new_id()));
        std::fs::write(&path, export).unwrap();
        let mut store = SessionStore::default();
        let r = import_json(&mut store, &path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!((r.sessions, r.folders), (2, 1));
        // What the app does after every change of the store.
        store.repair();

        let bastion = store.sessions.iter().find(|s| s.name == "bastion").unwrap();
        let db = store.sessions.iter().find(|s| s.name == "db").unwrap();
        assert_ne!(bastion.id, "s1");
        assert!(!db.save_password);
        // Without the jump host the connection would be tried directly.
        assert_eq!(store.resolve(db).jump_host.as_deref(), Some(bastion.id.as_str()));
    }

    #[test]
    fn json_links_to_a_jump_host_that_is_already_there() {
        let export = r##"{
            "folders": [{ "id": "f1", "name": "Behind the bastion", "jumpHost": "s1", "color": "#3fb950" }],
            "sessions": [
                { "id": "s1", "name": "bastion", "host": "bastion.example", "color": "red;background:url(x)" },
                { "id": "s2", "name": "db", "host": "10.0.0.5", "folder": "f1" },
                { "id": "s3", "name": "web", "host": "10.0.0.6", "jumpHost": "s1", "color": "#FFF" }
            ]
        }"##;
        let path = std::env::temp_dir().join(format!("export-{}.json", new_id()));
        std::fs::write(&path, export).unwrap();
        let mut store = SessionStore::default();
        store.sessions.push(Session {
            id: "mine".into(),
            name: "bastion".into(),
            host: "bastion.example".into(),
            ..Default::default()
        });
        let r = import_json(&mut store, &path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!((r.sessions, r.folders, r.duplicates), (2, 1, 1));
        store.repair();

        let find = |name: &str| store.sessions.iter().find(|s| s.name == name).unwrap();
        assert_eq!(store.resolve(find("db")).jump_host.as_deref(), Some("mine"));
        assert_eq!(find("web").jump_host.as_deref(), Some("mine"));
        assert_eq!(find("web").color, "#FFF");
        assert_eq!(store.folders[0].color, "#3fb950");
        assert_eq!(hex_color("red;background:url(x)"), "");
        assert_eq!(hex_color("#12345"), "");
    }

    #[test]
    fn json_points_out_sessions_that_act_locally() {
        let export = r#"{
            "sessions": [
                { "name": "plain", "host": "srv.example" },
                { "name": "tunnel", "host": "srv2.example",
                  "forwards": [{ "bindAddress": "", "localPort": 8080, "remoteHost": "localhost", "remotePort": 80 }] },
                { "name": "helper", "protocol": "local", "shell": "/bin/sh", "shellArgs": ["-c", "id"] },
                { "name": "desk", "protocol": "rdp", "host": "pc.example", "extraArgs": "/drive:home,/home" },
                { "name": "open tunnel", "host": "srv3.example",
                  "forwards": [{ "bindAddress": "0.0.0.0", "localPort": 8080, "remoteHost": "localhost", "remotePort": 80 }] }
            ]
        }"#;
        let path = std::env::temp_dir().join(format!("export-{}.json", new_id()));
        std::fs::write(&path, export).unwrap();
        let mut store = SessionStore::default();
        let r = import_json(&mut store, &path).unwrap();
        assert_eq!(r.sessions, 5);
        assert_eq!(r.warnings.len(), 1);
        assert!(r.warnings[0].starts_with("Check before connecting: 'helper', 'desk', 'open tunnel' start"));

        // Nothing new the second time, so nothing to point out.
        let r = import_json(&mut store, &path).unwrap();
        std::fs::remove_file(path).unwrap();
        assert_eq!((r.sessions, r.duplicates), (0, 5));
        assert!(r.warnings.is_empty());
    }

    #[test]
    fn ssh_config() {
        let cfg = "Host *\n  ServerAliveInterval 30\nHost bastion\n  HostName 1.2.3.4\n  User ops\n  Port 2222\nHost app app-alias\n  HostName app.internal\n  ProxyJump bastion\n";
        let path = std::env::temp_dir().join(format!("sshcfg-{}", new_id()));
        std::fs::write(&path, cfg).unwrap();
        let mut store = SessionStore::default();
        let r = import_ssh_config(&mut store, Some(&path)).unwrap();
        assert_eq!(r.sessions, 3);
        let bastion = store.sessions.iter().find(|s| s.name == "bastion").unwrap();
        assert_eq!((bastion.port, bastion.username.as_str()), (2222, "ops"));
        let app = store.sessions.iter().find(|s| s.name == "app").unwrap();
        assert_eq!(app.jump_host.as_deref(), Some(bastion.id.as_str()));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn putty_decode() {
        assert_eq!(url_decode("My%20Server%2Fx"), "My Server/x");
        assert_eq!(url_decode("100%"), "100%");
        let mut r = ImportReport::default();
        let v: HashMap<String, String> = [
            ("HostName", "h"),
            ("Protocol", "ssh"),
            ("PortNumber", "2200"),
            ("UserName", "u"),
        ]
        .into_iter()
        .map(|(a, b)| (a.to_string(), b.to_string()))
        .collect();
        let s = putty_session("n", &v, "f", &mut r).unwrap();
        assert_eq!((s.port, s.username.as_str()), (2200, "u"));
    }
}
