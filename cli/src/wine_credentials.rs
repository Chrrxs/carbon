//! Studio's sign-in locks inside a Wine prefix.
//!
//! A Studio is stopped only while its sign-in locks are held, so it never dies
//! halfway through rotating the credential every Studio shares (see
//! `studio_credentials`). Under Wine those named mutexes live in the prefix's
//! wineserver, so Carbon runs a tiny Windows helper through the Wine launcher,
//! in the stopped Studio's prefix: it takes the locks, answers `held`, and keeps
//! them until Carbon writes a newline (or after a hold limit, so a Carbon that
//! dies mid-stop cannot block every Studio's refresh). The helper is built
//! reproducibly from `native/studio-credential-lock.c` (`native/README.md`).

use std::{
	ffi::OsString,
	io::{BufRead, BufReader, Write},
	os::unix::ffi::OsStringExt,
	path::Path,
	process::{Child, ChildStdin, Command, Stdio},
	sync::mpsc,
	thread,
	time::{Duration, Instant},
};

use anyhow::{bail, Result};

use crate::studio_credentials::{OnLockTimeout, CREDENTIAL_LOCKS, CREDENTIAL_LOCK_TIMEOUT};

const HELPER: &[u8] = include_bytes!("../native/studio-credential-lock.exe");
/// The helper exits after holding this long, releasing the locks as abandoned.
const HOLD_LIMIT: Duration = Duration::from_secs(60);
/// Starting a Wine process can take seconds, more under x86 emulation.
const START_ALLOWANCE: Duration = Duration::from_secs(30);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(10);
/// The Wine settings that select Studio's prefix and wineserver.
const PREFIX_VARIABLES: [&str; 2] = ["WINEPREFIX", "WINESERVER"];

/// How a stop takes Studio's sign-in locks in the stopped Studio's Wine prefix.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CredentialLocks<'a> {
	/// The Wine launcher that runs the helper; without one nothing is locked.
	pub(crate) launcher: Option<&'a Path>,
	/// Replaces the embedded helper.
	pub(crate) helper: Option<&'a Path>,
	pub(crate) on_timeout: OnLockTimeout,
}

impl<'a> CredentialLocks<'a> {
	pub(crate) fn through(launcher: Option<&'a Path>, on_timeout: OnLockTimeout) -> Self {
		Self {
			launcher,
			helper: None,
			on_timeout,
		}
	}

	/// Run `stop` while holding the locks in the prefix that `environ`, the
	/// stopped Studio's `/proc/<pid>/environ`, selects. `stop` must wait until
	/// what it stops has exited.
	pub(crate) fn hold_while<T>(&self, environ: Option<&[u8]>, stop: impl FnOnce() -> Result<T>) -> Result<T> {
		let Some(launcher) = self.launcher else {
			crate::carbon_warn!("No Wine launcher is configured to take Studio's sign-in locks; stopping anyway");
			return stop();
		};
		let hold = match self.helper {
			Some(helper) => hold(launcher, helper, &prefix_environment(environ), CREDENTIAL_LOCK_TIMEOUT),
			None => match crate::studio::install_windows_helper("studio-credential-lock", "exe", HELPER) {
				Ok(helper) => hold(launcher, &helper, &prefix_environment(environ), CREDENTIAL_LOCK_TIMEOUT),
				Err(error) => Hold::Unavailable(format!("{error:#}")),
			},
		};
		let reason = match hold {
			Hold::Held(held) => {
				let stopped = stop();
				held.release();
				return stopped;
			}
			Hold::TimedOut => format!(
				"Studio held its sign-in lock for {} seconds",
				CREDENTIAL_LOCK_TIMEOUT.as_secs()
			),
			Hold::Unavailable(reason) => format!("could not take Studio's sign-in locks ({reason})"),
		};
		match self.on_timeout {
			OnLockTimeout::Refuse => bail!("{reason}; stopping nothing so its credential survives"),
			OnLockTimeout::StopAnyway => {
				crate::carbon_warn!("{reason}; stopping anyway");
				stop()
			}
		}
	}
}

/// The prefix variables of a process environment, to run the helper beside it.
fn prefix_environment(environ: Option<&[u8]>) -> Vec<(OsString, OsString)> {
	environ
		.unwrap_or_default()
		.split(|byte| *byte == 0)
		.filter_map(|entry| {
			let separator = entry.iter().position(|byte| *byte == b'=')?;
			let name = std::str::from_utf8(&entry[..separator]).ok()?;
			PREFIX_VARIABLES.contains(&name).then(|| {
				(
					OsString::from(name),
					OsString::from_vec(entry[separator + 1..].to_vec()),
				)
			})
		})
		.collect()
}

enum Hold {
	Held(HeldLocks),
	TimedOut,
	Unavailable(String),
}

/// The running helper, holding the locks until released or dropped.
struct HeldLocks {
	child: Child,
	stdin: Option<ChildStdin>,
}

impl HeldLocks {
	fn release(self) {
		drop(self);
	}
}

impl Drop for HeldLocks {
	fn drop(&mut self) {
		if let Some(mut stdin) = self.stdin.take() {
			let _ = stdin.write_all(b"\n");
		}
		let deadline = Instant::now() + RELEASE_TIMEOUT;
		while Instant::now() < deadline {
			match self.child.try_wait() {
				Ok(Some(_)) | Err(_) => return,
				Ok(None) => thread::sleep(Duration::from_millis(20)),
			}
		}
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

fn hold(launcher: &Path, helper: &Path, environment: &[(OsString, OsString)], wait: Duration) -> Hold {
	let mut child = match Command::new(launcher)
		.arg(helper)
		.arg(wait.as_millis().to_string())
		.arg(HOLD_LIMIT.as_millis().to_string())
		.args(CREDENTIAL_LOCKS)
		.envs(environment.iter().map(|(name, value)| (name, value)))
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::null())
		.spawn()
	{
		Ok(child) => child,
		Err(error) => return Hold::Unavailable(format!("the Wine launcher could not run the helper: {error}")),
	};
	let stdout = child.stdout.take().expect("the helper's stdout is piped");
	let (lines, replies) = mpsc::channel();
	thread::spawn(move || {
		for line in BufReader::new(stdout).lines() {
			let Ok(line) = line else { break };
			if lines.send(line).is_err() {
				break;
			}
		}
	});
	let deadline = Instant::now() + wait + START_ALLOWANCE;
	let outcome = loop {
		let remaining = deadline.saturating_duration_since(Instant::now());
		// A launcher may print its own lines before it execs Wine; only the helper's reply counts.
		match replies.recv_timeout(remaining) {
			Ok(line) => match line.trim() {
				"held" => {
					let stdin = child.stdin.take();
					return Hold::Held(HeldLocks { child, stdin });
				}
				"timeout" => break Hold::TimedOut,
				"error" => break Hold::Unavailable("the helper could not open a lock".to_owned()),
				_ => continue,
			},
			Err(mpsc::RecvTimeoutError::Timeout) => {
				break Hold::Unavailable("the helper did not start in time".to_owned())
			}
			Err(mpsc::RecvTimeoutError::Disconnected) => {
				let status = child.wait().map(|status| status.to_string()).unwrap_or_default();
				return Hold::Unavailable(format!("the helper exited ({status}) without taking the locks"));
			}
		}
	};
	let _ = child.kill();
	let _ = child.wait();
	outcome
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::fs;

	/// BLAKE3 of the reproducible helper build whose SHA-256 `native/README.md` records.
	const HELPER_BLAKE3: &str = "88122fc9417ccea170606350ea59a71184eb8bd5a1274f976002e07fe9b056ef";

	#[test]
	fn the_embedded_helper_is_the_reproducible_build() {
		assert!(HELPER.starts_with(b"MZ"));
		assert_eq!(blake3::hash(HELPER).to_hex().as_str(), HELPER_BLAKE3);
	}

	#[test]
	fn only_the_prefix_selection_is_taken_from_studio() {
		let environ = b"HOME=/home/u\0WINEPREFIX=/wine/prefix\0WINEDEBUG=-all\0WINESERVER=/opt/wineserver\0";
		assert_eq!(
			prefix_environment(Some(environ)),
			vec![
				(OsString::from("WINEPREFIX"), OsString::from("/wine/prefix")),
				(OsString::from("WINESERVER"), OsString::from("/opt/wineserver")),
			]
		);
		assert!(prefix_environment(None).is_empty());
	}

	/// A launcher that cannot run the helper must not block a requested stop,
	/// and must block one that has a graceful fallback.
	#[test]
	fn an_unavailable_helper_refuses_or_proceeds_by_policy() {
		let directory = tempfile::tempdir().unwrap();
		let helper = directory.path().join("helper.sh");
		fs::write(&helper, "exit 3\n").unwrap();
		let bash = Path::new("/bin/bash");
		let refuse = CredentialLocks {
			launcher: Some(bash),
			helper: Some(&helper),
			on_timeout: OnLockTimeout::Refuse,
		};
		let error = refuse.hold_while(None, || Ok(())).unwrap_err();
		assert!(format!("{error:#}").contains("stopping nothing"), "{error:#}");
		let proceed = CredentialLocks {
			on_timeout: OnLockTimeout::StopAnyway,
			..refuse
		};
		assert_eq!(proceed.hold_while(None, || Ok(7)).unwrap(), 7);
	}

	/// Under WSL, Windows interop runs the real helper against the host's own
	/// mutexes; the bash script stands in for a launcher's `exec wine "$exe"`.
	#[test]
	fn the_real_helper_holds_its_locks_until_released() {
		if std::env::var_os("WSL_DISTRO_NAME").is_none() {
			return;
		}
		let directory = tempfile::tempdir().unwrap();
		let helper = directory.path().join("studio-credential-lock.exe");
		fs::write(&helper, HELPER).unwrap();
		// Interop executes it directly, which needs the execute bit; `wine` only reads it.
		fs::set_permissions(&helper, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
		let script = directory.path().join("helper.sh");
		fs::write(
			&script,
			format!("echo preparing prefix\nexec '{}' \"$@\"\n", helper.display()),
		)
		.unwrap();

		let Hold::Held(held) = hold(Path::new("/bin/bash"), &script, &[], Duration::from_secs(20)) else {
			panic!("the helper did not take the locks");
		};
		held.release();
	}
}
