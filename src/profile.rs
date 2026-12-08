//! Locating the Zotero profile whose sidecar and tools.json we read.
//!
//! The profile root is the directory that holds `profiles.ini`. Without
//! `--profile`, the first profile a running Zotero uses is chosen, trying the
//! default profile first, or the default profile if Zotero isn't running. The
//! default is chosen the same way as `Zotero.Profile.getDefaultInProfilesDir()`
//! in chrome/content/zotero/xpcom/profile.js: the section with `Default=1`,
//! otherwise the last section.

use std::path::{Path, PathBuf};

/// The directory containing `profiles.ini` for the current user, if the
/// platform's home or app-data location can be determined. Matches where
/// Gecko's `nsXREDirProvider` puts it for vendor "Zotero", name "Zotero".
pub fn profile_root() -> Option<PathBuf> {
	#[cfg(target_os = "macos")]
	{
		let home = std::env::var_os("HOME")?;
		Some(PathBuf::from(home).join("Library/Application Support/Zotero"))
	}
	#[cfg(target_os = "windows")]
	{
		let appdata = std::env::var_os("APPDATA")?;
		Some(PathBuf::from(appdata).join("Zotero").join("Zotero"))
	}
	#[cfg(not(any(target_os = "macos", target_os = "windows")))]
	{
		let home = PathBuf::from(std::env::var_os("HOME")?);
		Some(linux_profile_root(
			&home,
			std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
			std::env::var_os("MOZ_LEGACY_HOME").is_some_and(|v| v.as_encoded_bytes().first() == Some(&b'1')),
		))
	}
}

/// `~/.zotero/zotero` if it exists or `MOZ_LEGACY_HOME=1` forces it, otherwise
/// `$XDG_CONFIG_HOME/zotero/zotero`. A relative `XDG_CONFIG_HOME` is invalid
/// per the XDG spec and ignored, as Gecko does.
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn linux_profile_root(home: &Path, xdg_config_home: Option<PathBuf>, force_legacy: bool) -> PathBuf {
	let legacy = home.join(".zotero/zotero");
	if force_legacy || legacy.is_dir() {
		return legacy;
	}
	let config = xdg_config_home
		.filter(|dir| dir.is_absolute())
		.unwrap_or_else(|| home.join(".config"));
	config.join("zotero/zotero")
}

/// The profile directories listed in `profiles.ini` under `root` that exist,
/// the default profile first, then in file order. Empty if `profiles.ini` is
/// missing. Other read failures are errors, so they aren't mistaken for Zotero
/// never having run.
pub fn profiles(root: &Path) -> std::io::Result<Vec<PathBuf>> {
	match std::fs::read_to_string(root.join("profiles.ini")) {
		Ok(ini) => Ok(profiles_from_ini(root, &ini)),
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
		Err(e) => Err(e),
	}
}

fn profiles_from_ini(root: &Path, ini: &str) -> Vec<PathBuf> {
	let mut sections: Vec<Vec<(String, String)>> = Vec::new();
	let mut default: Option<usize> = None;
	for line in ini.lines() {
		let line = line.trim();
		if line.starts_with('[') && line.ends_with(']') {
			sections.push(Vec::new());
		} else if let (Some(section), Some((key, value))) = (sections.last_mut(), line.split_once('=')) {
			section.push((key.to_string(), value.to_string()));
		}
	}
	for (i, section) in sections.iter().enumerate() {
		if section.iter().any(|(k, v)| k == "Default" && v == "1") {
			default = Some(i);
		}
	}
	// Without a Default=1 section, the last section is the default
	if let Some(i) = default.or(sections.len().checked_sub(1)) {
		let section = sections.remove(i);
		sections.insert(0, section);
	}
	sections
		.iter()
		.filter_map(|section| {
			let get = |name: &str| section.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
			let path = get("Path")?;
			let dir = if get("IsRelative") == Some("1") {
				path.split('/').fold(root.to_path_buf(), |dir, part| dir.join(part))
			} else {
				PathBuf::from(path)
			};
			dir.is_dir().then_some(dir)
		})
		.collect()
}

/// The first of `profiles` that a running Zotero uses, or else the first.
pub fn current(profiles: &[PathBuf]) -> Option<&PathBuf> {
	profiles.iter().find(|dir| is_running(dir)).or(profiles.first())
}

/// Whether a running Zotero uses the profile. Gecko locks the profile while
/// it runs, and the system releases the lock when the process exits, even
/// after a crash.
#[cfg(unix)]
pub fn is_running(dir: &Path) -> bool {
	use std::os::fd::AsRawFd;
	// Gecko holds an fcntl write lock on .parentlock. Asking whether a read
	// lock could be taken reports it without taking one. (flock(), which
	// File::try_lock() uses, doesn't see fcntl locks.)
	let Ok(file) = std::fs::File::open(dir.join(".parentlock")) else {
		return false;
	};
	// SAFETY: flock is plain old data, for which all zeroes is valid
	let mut lock: libc::flock = unsafe { std::mem::zeroed() };
	lock.l_type = libc::F_RDLCK as _;
	lock.l_whence = libc::SEEK_SET as _;
	// SAFETY: the descriptor is open for the call, and lock is a valid flock
	let result = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETLK, &mut lock) };
	result == 0 && libc::c_int::from(lock.l_type) != libc::c_int::from(libc::F_UNLCK)
}

/// Whether a running Zotero uses the profile. Gecko keeps parent.lock open
/// without sharing it while it runs.
#[cfg(windows)]
pub fn is_running(dir: &Path) -> bool {
	const ERROR_SHARING_VIOLATION: i32 = 32;
	matches!(
		std::fs::File::open(dir.join("parent.lock")),
		Err(e) if e.raw_os_error() == Some(ERROR_SHARING_VIOLATION)
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn lists_the_default_profile_first() {
		let root = tempfile::tempdir().unwrap();
		let root = root.path();
		for name in ["a.first", "b.default", "c.last"] {
			std::fs::create_dir_all(root.join("Profiles").join(name)).unwrap();
		}
		let ini = "[General]\nStartWithLastProfile=1\n\n\
			[Profile0]\nName=first\nIsRelative=1\nPath=Profiles/a.first\n\n\
			[Profile1]\nName=default\nIsRelative=1\nPath=Profiles/b.default\nDefault=1\n\n\
			[Profile2]\nName=last\nIsRelative=1\nPath=Profiles/c.last\n";
		let dir = |name| root.join("Profiles").join(name);
		assert_eq!(
			profiles_from_ini(root, ini),
			[dir("b.default"), dir("a.first"), dir("c.last")]
		);

		// Without Default=1, the last section is the default
		let ini = ini.replace("Default=1\n", "");
		assert_eq!(
			profiles_from_ini(root, &ini),
			[dir("c.last"), dir("a.first"), dir("b.default")]
		);
	}

	#[test]
	fn leaves_out_missing_profile_dirs() {
		let root = tempfile::tempdir().unwrap();
		let ini = "[Profile0]\nIsRelative=1\nPath=Profiles/gone\nDefault=1\n";
		assert!(profiles_from_ini(root.path(), ini).is_empty());
	}

	#[test]
	fn a_profile_nothing_locked_is_not_running() {
		let dir = tempfile::tempdir().unwrap();
		assert!(!is_running(dir.path()));
		// Left behind by a Zotero that has quit
		std::fs::write(dir.path().join(".parentlock"), "").unwrap();
		std::fs::write(dir.path().join("parent.lock"), "").unwrap();
		assert!(!is_running(dir.path()));
	}

	#[cfg(not(any(target_os = "macos", target_os = "windows")))]
	#[test]
	fn linux_root_prefers_existing_legacy_dir_then_xdg() {
		let home = tempfile::tempdir().unwrap();
		let home = home.path();
		let xdg = Some(PathBuf::from("/xdg"));

		assert_eq!(
			linux_profile_root(home, None, false),
			home.join(".config/zotero/zotero")
		);
		assert_eq!(
			linux_profile_root(home, xdg.clone(), false),
			PathBuf::from("/xdg/zotero/zotero")
		);
		// A relative XDG_CONFIG_HOME is ignored
		assert_eq!(
			linux_profile_root(home, Some(PathBuf::from("rel")), false),
			home.join(".config/zotero/zotero")
		);
		assert_eq!(linux_profile_root(home, xdg.clone(), true), home.join(".zotero/zotero"));

		std::fs::create_dir_all(home.join(".zotero/zotero")).unwrap();
		assert_eq!(linux_profile_root(home, xdg, false), home.join(".zotero/zotero"));
	}
}
