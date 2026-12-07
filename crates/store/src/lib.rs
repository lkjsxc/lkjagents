// Migration reports deliberately share one metadata-only success/error shape.
// These bounded batch CLI paths do not benefit from boxing every report.
#![allow(clippy::result_large_err)]
pub mod ledger;
pub mod sources;
pub mod store;
pub mod strict;
pub use store::{AuthorityRead, Store, diff, file_error, import};

pub mod mail;

pub mod native;
pub mod native_root;

pub mod clock;

pub mod inbox;

pub mod commands;
pub mod freeze;
pub mod model_policy;
pub mod owner_posts;

pub mod reverse;

pub mod parked;
