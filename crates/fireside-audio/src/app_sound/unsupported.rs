//! No way to capture one application's sound here yet.

use std::sync::atomic::AtomicBool;

use super::Pipe;

const WHY: &str = "sharing an application's sound needs Windows 10 version 2004 or later";

pub fn supported() -> Result<(), &'static str> {
    Err(WHY)
}

pub fn check(_: usize) -> Result<(), String> {
    Err(WHY.into())
}

pub fn capture(_: usize, _: &AtomicBool, _: &mut Pipe) -> Result<(), String> {
    Err(WHY.into())
}
