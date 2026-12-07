//! Finding CryEngine's Resource Compiler (`rc.exe`).
//!
//! Search order, first existing file wins:
//!
//! 1. the path the user configured (GUI "RC Path", CLI `--rc`);
//! 2. the `CE_RC_EXE` environment variable;
//! 3. `ENG_RootPath` under `HKEY_CURRENT_USER\Software\Crytek\Settings`
//!    (then `HKEY_LOCAL_MACHINE`): the engine Sandbox/RC last ran from;
//! 4. the engines registered with CrySelect / the Launcher in
//!    `%ProgramData%\Crytek\CRYENGINE\cryengine.json`, newest version first;
//! 5. every `<vendor>\<engine>\<version>` under the Launcher's `enginesDir`
//!    (`%LOCALAPPDATA%\CRYTEK\CRYENGINE Launcher\settings.json`), newest first;
//! 6. the historical default `S:\Crytek\crytek\cryengine-57-lts\5.7.1`.
//!
//! An engine root becomes `<root>\Tools\rc\rc.exe`. The bare name `rc.exe` is
//! never looked up on `PATH`: that is usually the Windows SDK resource
//! compiler, not CryEngine's.

use serde::Serialize;
use serde_json::Value;
use std::{
    cmp::Ordering,
    fs,
    path::{Path, PathBuf},
    sync::OnceLock,
};

/// The historical hard-coded location, kept as the last resort.
pub const LEGACY_DEFAULT_RC_EXE: &str = r"S:\Crytek\crytek\cryengine-57-lts\5.7.1\Tools\rc\rc.exe";

pub const SOURCE_CONFIGURED: &str = "RC Path";
pub const SOURCE_ENVIRONMENT: &str = "CE_RC_EXE";
pub const SOURCE_REGISTRY: &str = "registry ENG_RootPath";
pub const SOURCE_ENGINE_LIST: &str = "cryengine.json";
pub const SOURCE_LAUNCHER: &str = "Launcher enginesDir";
pub const SOURCE_LEGACY: &str = "default RC";

/// One place `rc.exe` may be.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RcCandidate {
    pub source: &'static str,
    pub path: PathBuf,
    pub exists: bool,
}

/// The outcome of a search: the chosen `rc.exe` (if any) and every place
/// that was considered, in order.
#[derive(Debug, Clone, Serialize)]
pub struct RcLocation {
    pub path: Option<PathBuf>,
    pub source: &'static str,
    /// A path was configured but does not name an existing file.
    pub configured_invalid: bool,
    pub candidates: Vec<RcCandidate>,
}

/// Search with the machine's environment, registry and Launcher files. The
/// installed-engine part is read once per process; only the `is_file` checks
/// run on every call, so it is cheap enough for a UI frame.
pub fn locate(configured: Option<&Path>) -> RcLocation {
    let environment = std::env::var_os(SOURCE_ENVIRONMENT).map(PathBuf::from);
    locate_among(configured, environment.as_deref(), installed_candidates())
}

/// [`locate`] with explicit inputs (tests and callers with their own sources).
pub fn locate_among(
    configured: Option<&Path>,
    environment: Option<&Path>,
    installed: &[(&'static str, PathBuf)],
) -> RcLocation {
    let configured = configured.filter(|path| !path.as_os_str().is_empty());
    let mut candidates = Vec::new();
    let mut push = |source: &'static str, path: &Path| {
        if !candidates.iter().any(|known: &RcCandidate| same_path(&known.path, path)) {
            candidates.push(RcCandidate { source, path: path.to_path_buf(), exists: path.is_file() });
        }
    };
    if let Some(path) = configured {
        push(SOURCE_CONFIGURED, path);
    }
    if let Some(path) = environment.filter(|path| !path.as_os_str().is_empty()) {
        push(SOURCE_ENVIRONMENT, path);
    }
    for (source, path) in installed {
        push(source, path);
    }
    let chosen = candidates.iter().find(|candidate| candidate.exists);
    RcLocation {
        path: chosen.map(|candidate| candidate.path.clone()),
        source: chosen.map_or("", |candidate| candidate.source),
        configured_invalid: configured.is_some_and(|path| !path.is_file()),
        candidates,
    }
}

/// Sources 3–6, unchecked, read once per process.
pub fn installed_candidates() -> &'static [(&'static str, PathBuf)] {
    static CACHE: OnceLock<Vec<(&'static str, PathBuf)>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let mut found = Vec::new();
        for root in registry::engine_roots() {
            found.push((SOURCE_REGISTRY, rc_in_engine_root(&root)));
        }
        if let Some(program_data) = std::env::var_os("ProgramData") {
            let list = Path::new(&program_data).join(r"Crytek\CRYENGINE\cryengine.json");
            if let Ok(text) = fs::read_to_string(list) {
                found.extend(engine_list_roots(&text).iter().map(|root| (SOURCE_ENGINE_LIST, rc_in_engine_root(root))));
            }
        }
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let settings = Path::new(&local).join(r"CRYTEK\CRYENGINE Launcher\settings.json");
            if let Some(engines) = fs::read_to_string(settings).ok().and_then(|text| launcher_engines_dir(&text)) {
                found.extend(scan_engines_dir(&engines).into_iter().map(|rc| (SOURCE_LAUNCHER, rc)));
            }
        }
        found.push((SOURCE_LEGACY, PathBuf::from(LEGACY_DEFAULT_RC_EXE)));
        found
    })
}

/// `<root>\Tools\rc\rc.exe`. A `.cryengine` file stands for its folder.
pub fn rc_in_engine_root(root: &Path) -> PathBuf {
    let root = if root.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("cryengine")) {
        root.parent().unwrap_or(root)
    } else {
        root
    };
    root.join("Tools").join("rc").join("rc.exe")
}

/// Engine roots from `cryengine.json` (`{"<id>": {"info": {"version"}, "uri"}}`),
/// newest version first.
pub fn engine_list_roots(text: &str) -> Vec<PathBuf> {
    let Ok(Value::Object(engines)) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let mut roots = engines
        .values()
        .filter_map(|engine| {
            let uri = engine.get("uri")?.as_str()?;
            let version = engine.pointer("/info/version").and_then(Value::as_str).unwrap_or("");
            Some((version.to_owned(), PathBuf::from(uri)))
        })
        .collect::<Vec<_>>();
    roots.sort_by(|a, b| compare_versions(&b.0, &a.0));
    roots.into_iter().map(|(_, uri)| uri).collect()
}

/// `settings.enginesDir` from the Launcher's `settings.json`.
pub fn launcher_engines_dir(text: &str) -> Option<PathBuf> {
    let value = serde_json::from_str::<Value>(text).ok()?;
    let dir = value.pointer("/settings/enginesDir")?.as_str()?;
    (!dir.trim().is_empty()).then(|| PathBuf::from(dir))
}

/// Every existing `<engines>\<vendor>\<engine>\<version>\Tools\rc\rc.exe`,
/// newest version first.
pub fn scan_engines_dir(engines: &Path) -> Vec<PathBuf> {
    let children = |dir: &Path| -> Vec<PathBuf> {
        fs::read_dir(dir)
            .map(|entries| entries.flatten().map(|entry| entry.path()).filter(|path| path.is_dir()).collect())
            .unwrap_or_default()
    };
    let mut found = Vec::new();
    for vendor in children(engines) {
        for engine in children(&vendor) {
            for version in children(&engine) {
                let rc = rc_in_engine_root(&version);
                if rc.is_file() {
                    let label = version.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
                    found.push((label, rc));
                }
            }
        }
    }
    found.sort_by(|a, b| compare_versions(&b.0, &a.0).then_with(|| a.1.cmp(&b.1)));
    found.into_iter().map(|(_, rc)| rc).collect()
}

/// Dotted numeric comparison ("5.10.0" > "5.7.1"); non-numeric parts compare
/// as text.
fn compare_versions(a: &str, b: &str) -> Ordering {
    let mut left = a.split(['.', '-', '_']);
    let mut right = b.split(['.', '-', '_']);
    loop {
        match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let order = match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(x), Ok(y)) => x.cmp(&y),
                    _ => x.cmp(y),
                };
                if order != Ordering::Equal {
                    return order;
                }
            }
        }
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    let normal = |path: &Path| path.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase();
    normal(a) == normal(b)
}

#[cfg(windows)]
mod registry {
    use std::{ffi::c_void, os::windows::ffi::OsStringExt, path::PathBuf};

    const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002u32 as i32 as isize;
    const RRF_RT_REG_SZ: u32 = 0x0000_0002;

    #[link(name = "advapi32")]
    extern "system" {
        fn RegGetValueW(
            key: isize,
            subkey: *const u16,
            value: *const u16,
            flags: u32,
            kind: *mut u32,
            data: *mut c_void,
            size: *mut u32,
        ) -> i32;
    }

    /// `ENG_RootPath` from HKCU, then HKLM.
    pub fn engine_roots() -> Vec<PathBuf> {
        [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE]
            .into_iter()
            .filter_map(|hive| read_string(hive, r"Software\Crytek\Settings", "ENG_RootPath"))
            .filter(|text| !text.trim().is_empty())
            .map(PathBuf::from)
            .collect()
    }

    fn read_string(hive: isize, subkey: &str, value: &str) -> Option<String> {
        let wide = |text: &str| text.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
        let (subkey, value) = (wide(subkey), wide(value));
        let mut size = 0u32;
        // SAFETY: valid NUL-terminated strings; a null buffer asks for the size.
        let status = unsafe {
            RegGetValueW(hive, subkey.as_ptr(), value.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), std::ptr::null_mut(), &mut size)
        };
        if status != 0 || size < 2 {
            return None;
        }
        let mut buffer = vec![0u16; (size as usize).div_ceil(2)];
        // SAFETY: the buffer holds `size` bytes, as RegGetValueW reported.
        let status = unsafe {
            RegGetValueW(
                hive,
                subkey.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut size,
            )
        };
        if status != 0 {
            return None;
        }
        let length = buffer.iter().position(|&unit| unit == 0).unwrap_or(buffer.len());
        Some(std::ffi::OsString::from_wide(&buffer[..length]).to_string_lossy().into_owned())
    }
}

#[cfg(not(windows))]
mod registry {
    pub fn engine_roots() -> Vec<std::path::PathBuf> {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rc-locate-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_engine(root: &Path) -> PathBuf {
        let rc = rc_in_engine_root(root);
        fs::create_dir_all(rc.parent().unwrap()).unwrap();
        fs::write(&rc, b"MZ").unwrap();
        rc
    }

    #[test]
    fn engine_root_and_cryengine_file_map_to_tools_rc() {
        let expected = Path::new(r"D:\E\5.7.1").join("Tools").join("rc").join("rc.exe");
        assert_eq!(rc_in_engine_root(Path::new(r"D:\E\5.7.1")), expected);
        assert_eq!(rc_in_engine_root(Path::new(r"D:\E\5.7.1\cryengine.cryengine")), expected);
    }

    #[test]
    fn engine_list_is_read_newest_first() {
        let text = r#"{
            "engine-5.7": {"info": {"id": "engine-5.7", "version": "5.7.1"}, "uri": "D:\\E\\5.7.1\\cryengine.cryengine"},
            "engine-5.10": {"info": {"version": "5.10.0"}, "uri": "D:\\E\\5.10.0\\cryengine.cryengine"},
            "broken": {"info": {}}
        }"#;
        assert_eq!(
            engine_list_roots(text),
            [PathBuf::from(r"D:\E\5.10.0\cryengine.cryengine"), PathBuf::from(r"D:\E\5.7.1\cryengine.cryengine")]
        );
        assert!(engine_list_roots("not json").is_empty());
    }

    #[test]
    fn launcher_settings_give_the_engines_dir() {
        let text = r#"{"version": 2, "settings": {"enginesDir": "D:\\CRYENGINE\\Engines"}}"#;
        assert_eq!(launcher_engines_dir(text), Some(PathBuf::from(r"D:\CRYENGINE\Engines")));
        assert_eq!(launcher_engines_dir(r#"{"settings": {"enginesDir": ""}}"#), None);
    }

    #[test]
    fn engines_dir_scan_finds_each_version_newest_first() {
        let dir = scratch("scan");
        let old = fake_engine(&dir.join(r"crytek\cryengine-57-lts\5.7.1"));
        let new = fake_engine(&dir.join(r"crytek\cryengine-510\5.10.0"));
        fs::create_dir_all(dir.join(r"crytek\empty\1.0")).unwrap();
        assert_eq!(scan_engines_dir(&dir), [new, old]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn first_existing_candidate_wins_and_a_bad_configured_path_is_flagged() {
        let dir = scratch("order");
        let env_rc = fake_engine(&dir.join("env"));
        let installed_rc = fake_engine(&dir.join("installed"));
        let missing = dir.join("missing").join("rc.exe");
        let installed = vec![(SOURCE_REGISTRY, missing.clone()), (SOURCE_ENGINE_LIST, installed_rc.clone())];

        let configured = locate_among(Some(&installed_rc), Some(&env_rc), &installed);
        assert_eq!((configured.path.as_deref(), configured.source), (Some(installed_rc.as_path()), SOURCE_CONFIGURED));
        assert!(!configured.configured_invalid);
        assert_eq!(configured.candidates.len(), 3, "the duplicate installed entry is listed once");

        let bad = locate_among(Some(&missing), Some(&env_rc), &installed);
        assert_eq!((bad.path.as_deref(), bad.source), (Some(env_rc.as_path()), SOURCE_ENVIRONMENT));
        assert!(bad.configured_invalid);

        let found = locate_among(None, None, &installed);
        assert_eq!((found.path.as_deref(), found.source), (Some(installed_rc.as_path()), SOURCE_ENGINE_LIST));

        let none = locate_among(None, None, &[(SOURCE_LEGACY, missing)]);
        assert_eq!((none.path, none.source, none.configured_invalid), (None, "", false));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn versions_compare_numerically() {
        assert_eq!(compare_versions("5.10.0", "5.7.1"), Ordering::Greater);
        assert_eq!(compare_versions("5.7", "5.7.1"), Ordering::Less);
        assert_eq!(compare_versions("5.7.1", "5.7.1"), Ordering::Equal);
    }
}
