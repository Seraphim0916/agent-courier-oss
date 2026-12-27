//! The local bridge against a synthetic peer, and what counts as proof of a start.

mod admission;
mod witness;

use courier_core::*;
use courier_testkit::*;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
