//! The ten invariants of the engine, and each adapter against a program or socket made up here.

mod adapters;
mod codex_ws;
mod invariants;

use courier_core::AdapterOutcomeKind::*;
use courier_core::*;
use courier_testkit::*;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::time::Duration;

const T0: i64 = 1_700_000_000_000;
