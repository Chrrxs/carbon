#![allow(clippy::new_without_default)]

use rbx_dom_weak::{types::Variant, UstrMap};

pub(crate) mod artifact_resolution;
pub mod artifact_store;
pub mod cli;
pub(crate) mod composite;
pub mod config;
pub mod constants;
pub mod core;
pub mod crash_handler;
pub mod ext;
pub mod installer;
pub mod logger;
pub(crate) mod manifest_identity;
pub mod place_diff;
pub mod program;
pub mod project;
pub(crate) mod quick_save;
pub(crate) mod recovery;
pub mod resolution;
pub mod server;
pub mod sessions;
pub mod source;
mod source_wire;
pub mod studio;
#[cfg(any(target_os = "linux", target_os = "windows"))]
pub(crate) mod studio_credentials;
pub(crate) mod studio_desktop;
pub(crate) mod studio_plugin;
#[cfg(target_os = "linux")]
pub(crate) mod studio_wine;
pub mod util;
#[cfg(target_os = "linux")]
pub(crate) mod wine_credentials;

/// Global type for snapshot and instance properties
pub type Properties = UstrMap<Variant>;

/// A shorter way to lock the Mutex
#[macro_export]
macro_rules! lock {
	($mutex:expr) => {
		$mutex.lock().expect("Tried to lock Mutex that panicked!")
	};
}
