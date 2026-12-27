//! An accepted batch waits for its receipt: which time counts, and how long an open question may
//! hold the wait.

mod clock;
mod modal;

use courier_core::DeliveryStage::*;
use courier_core::*;
use courier_testkit::*;
