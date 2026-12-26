//! `fleet-build`: building the delivery planes of a fleet and handing their closures to the cache.
//! Ported from the shell script of the deploying repository piece by piece; what a rule is there for is named at its test.
//! Which machines, planes and packages exist is the caller's: nothing here names one.

pub mod cache;
pub mod freshness;
pub mod nocompile;
pub mod plan;
pub mod queue;
pub mod realize;
pub mod records;
pub mod select;

#[cfg(test)]
mod testing;
