//! Studio's shared sign-in credential, and stopping Studio processes safely.
//!
//! Every Studio on a Windows host signs in with one stored OAuth credential.
//! Roblox rotates it whenever a Studio refreshes its access token, which any
//! Studio process does once the shared token is near expiry, including a local
//! test server in its first second: the token response carries a replacement
//! and the previous credential is revoked. Studio serializes that refresh
//! across processes with the named mutexes below and persists the replacement
//! before releasing them.
//!
//! A process terminated inside that window takes the only valid credential
//! with it. The next Studio to start is refused (`invalid_grant`, "Token has
//! been revoked"), signs the host's shared web session out, and every running
//! Studio loses authentication with it. Carbon therefore stops a Studio
//! process only while holding those mutexes itself: a refresh in flight
//! finishes first, and no new one starts until the process is gone.

use std::time::Duration;

/// Studio's cross-process locks around refreshing and storing the credential,
/// in the order Carbon takes them.
pub(crate) const CREDENTIAL_LOCKS: [&str; 2] = [
	"www.roblox.com-RefreshingAccessTokenMutex-Studio",
	"www.roblox.com-oauth2RefreshToken-Studio",
];

/// How long a stop waits for a Studio to finish refreshing. A refresh takes
/// well under a second; a lock held this long belongs to a Studio that is stuck.
pub(crate) const CREDENTIAL_LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// Exit code of a guarded script that refused to stop anything.
pub(crate) const CREDENTIAL_LOCK_REFUSED_EXIT: i32 = 4;

/// What a stop does when Studio's locks stay held past the timeout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OnLockTimeout {
	/// Stop nothing and exit with [`CREDENTIAL_LOCK_REFUSED_EXIT`], for a stop
	/// that has a graceful fallback.
	Refuse,
	/// Stop anyway, for a stop the user asked for.
	StopAnyway,
}

/// PowerShell defining `Invoke-CarbonCredentialGuard`. It takes each lock in
/// order, runs `-Stop` while holding them, and releases them afterwards, also
/// when `-Stop` exits the script. A lock abandoned by a terminated holder is
/// acquired. `-Stop` must wait for every process it stops to exit.
pub(crate) fn guard_function() -> String {
	format!(
		r#"
function Invoke-CarbonCredentialGuard([string[]]$Locks, [int]$TimeoutMilliseconds, [bool]$StopAnyway, [scriptblock]$Stop) {{
	$carbonHeldLocks = New-Object System.Collections.Generic.List[System.Threading.Mutex]
	$carbonLockDeadline = [DateTime]::UtcNow.AddMilliseconds($TimeoutMilliseconds)
	try {{
		foreach ($carbonLockName in $Locks) {{
			$carbonLock = New-Object System.Threading.Mutex($false, $carbonLockName)
			$carbonLockWait = [int][Math]::Max(0, ($carbonLockDeadline - [DateTime]::UtcNow).TotalMilliseconds)
			try {{ $carbonLockAcquired = $carbonLock.WaitOne($carbonLockWait) }} catch [System.Threading.AbandonedMutexException] {{ $carbonLockAcquired = $true }}
			if ($carbonLockAcquired) {{
				$carbonHeldLocks.Add($carbonLock)
				continue
			}}
			$carbonLock.Dispose()
			if (-not $StopAnyway) {{
				[Console]::Error.WriteLine("Studio held its sign-in lock $carbonLockName for $($TimeoutMilliseconds / 1000) seconds; stopping nothing so its credential survives")
				exit {refused}
			}}
			[Console]::Error.WriteLine("Studio held its sign-in lock $carbonLockName for $($TimeoutMilliseconds / 1000) seconds; stopping anyway")
			break
		}}
		& $Stop
	}} finally {{
		for ($carbonLockIndex = $carbonHeldLocks.Count - 1; $carbonLockIndex -ge 0; $carbonLockIndex--) {{
			$carbonHeldLocks[$carbonLockIndex].ReleaseMutex()
			$carbonHeldLocks[$carbonLockIndex].Dispose()
		}}
	}}
}}
"#,
		refused = CREDENTIAL_LOCK_REFUSED_EXIT,
	)
}

/// PowerShell calling `Invoke-CarbonCredentialGuard` around `stop` with
/// Studio's credential locks. Requires [`guard_function`] earlier in the script.
pub(crate) fn guard_call(stop: &str, on_timeout: OnLockTimeout) -> String {
	guard_call_with(&CREDENTIAL_LOCKS, CREDENTIAL_LOCK_TIMEOUT, stop, on_timeout)
}

/// A complete guarded stop: [`guard_function`] followed by [`guard_call`].
pub(crate) fn guarded(stop: &str, on_timeout: OnLockTimeout) -> String {
	format!("{}\n{}", guard_function(), guard_call(stop, on_timeout))
}

fn guard_call_with(locks: &[&str], timeout: Duration, stop: &str, on_timeout: OnLockTimeout) -> String {
	let locks = locks
		.iter()
		.map(|name| {
			debug_assert!(!name.contains('\''), "lock names are quoted literally");
			format!("'{name}'")
		})
		.collect::<Vec<_>>()
		.join(", ");
	let stop_anyway = match on_timeout {
		OnLockTimeout::Refuse => "$false",
		OnLockTimeout::StopAnyway => "$true",
	};
	format!(
		"Invoke-CarbonCredentialGuard -Locks @({locks}) -TimeoutMilliseconds {timeout} -StopAnyway {stop_anyway} -Stop {{\n{stop}\n}}\n",
		timeout = timeout.as_millis(),
	)
}

#[cfg(all(test, any(target_os = "linux", target_os = "windows")))]
mod tests {
	use super::*;
	use std::{
		process::{Child, Command, Stdio},
		time::Instant,
	};

	fn powershell() -> Option<Command> {
		#[cfg(target_os = "linux")]
		std::env::var_os("WSL_DISTRO_NAME")?;
		let mut command = Command::new("powershell.exe");
		command.args(["-NoProfile", "-NonInteractive", "-Command"]);
		Some(command)
	}

	/// A fresh lock name, so the test never contends with a real Studio.
	fn test_lock() -> String {
		format!("carbon-test-credential-lock-{}", uuid::Uuid::new_v4().simple())
	}

	/// A PowerShell process that holds `lock` for `seconds`, once it reports it.
	fn hold(lock: &str, seconds: u64) -> Child {
		let mut holder = powershell()
			.unwrap()
			.arg(format!(
				"$lock = New-Object System.Threading.Mutex($false, '{lock}'); $null = $lock.WaitOne(); \
				 [Console]::Out.WriteLine('held'); [Console]::Out.Flush(); Start-Sleep -Seconds {seconds}; \
				 $lock.ReleaseMutex()"
			))
			.stdout(Stdio::piped())
			.spawn()
			.unwrap();
		let mut line = String::new();
		std::io::BufRead::read_line(&mut std::io::BufReader::new(holder.stdout.as_mut().unwrap()), &mut line).unwrap();
		assert_eq!(line.trim(), "held");
		holder
	}

	/// Runs a guarded stop that records the moment it ran.
	fn run_guarded(locks: &[&str], timeout: Duration, on_timeout: OnLockTimeout) -> (std::process::Output, Duration) {
		let stop = "[Console]::Out.WriteLine('stopped')";
		let script = format!(
			"{}\n{}",
			guard_function(),
			guard_call_with(locks, timeout, stop, on_timeout)
		);
		let started = Instant::now();
		let output = powershell().unwrap().arg(script).output().unwrap();
		(output, started.elapsed())
	}

	#[test]
	fn stop_waits_until_studio_releases_its_credential_locks() {
		if powershell().is_none() {
			return;
		}
		let (first, second) = (test_lock(), test_lock());
		let mut holder = hold(&second, 3);

		let (output, elapsed) = run_guarded(&[&first, &second], Duration::from_secs(30), OnLockTimeout::Refuse);
		holder.wait().unwrap();

		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "stopped");
		assert!(
			elapsed >= Duration::from_secs(2),
			"the stop ran after {elapsed:?}, while a Studio still held its lock"
		);
	}

	#[test]
	fn stop_refuses_while_a_stuck_studio_keeps_its_credential_lock() {
		if powershell().is_none() {
			return;
		}
		let lock = test_lock();
		let mut holder = hold(&lock, 20);

		let (output, _) = run_guarded(&[&lock], Duration::from_millis(500), OnLockTimeout::Refuse);
		holder.kill().unwrap();
		holder.wait().unwrap();

		assert_eq!(output.status.code(), Some(CREDENTIAL_LOCK_REFUSED_EXIT));
		assert!(
			String::from_utf8_lossy(&output.stdout).trim().is_empty(),
			"nothing may be stopped"
		);
	}

	#[test]
	fn requested_stop_proceeds_past_a_stuck_studio() {
		if powershell().is_none() {
			return;
		}
		let lock = test_lock();
		let mut holder = hold(&lock, 20);

		let (output, _) = run_guarded(&[&lock], Duration::from_millis(500), OnLockTimeout::StopAnyway);
		holder.kill().unwrap();
		holder.wait().unwrap();

		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "stopped");
	}

	#[test]
	fn locks_are_released_when_the_stop_exits_the_script() {
		if powershell().is_none() {
			return;
		}
		let lock = test_lock();
		let script = format!(
			"{}\n{}",
			guard_function(),
			guard_call_with(&[&lock], Duration::from_secs(5), "exit 3", OnLockTimeout::Refuse)
		);
		// The guarded script runs as a native child of one PowerShell, which then
		// probes the lock; a lock the guard failed to release reads as abandoned.
		let encoded = base64::Engine::encode(
			&base64::engine::general_purpose::STANDARD,
			script.encode_utf16().flat_map(u16::to_le_bytes).collect::<Vec<_>>(),
		);
		let output = powershell()
			.unwrap()
			.arg(format!(
				"powershell.exe -NoProfile -NonInteractive -EncodedCommand {encoded}; $code = $LASTEXITCODE; \
				 $lock = New-Object System.Threading.Mutex($false, '{lock}'); \
				 try {{ $state = $lock.WaitOne(0) }} catch [System.Threading.AbandonedMutexException] {{ $state = 'abandoned' }}; \
				 [Console]::Out.WriteLine(\"$code $state\")"
			))
			.output()
			.unwrap();
		assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
		assert_eq!(
			String::from_utf8_lossy(&output.stdout).trim(),
			"3 True",
			"{}",
			String::from_utf8_lossy(&output.stderr)
		);
	}
}
