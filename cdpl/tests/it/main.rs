//! Integration tests for the publisher/receiver: one test target instead of four.
//!
//! Each former `tests/*.rs` is a module here, so the suite links the dependency
//! closure once instead of once per file (build-efficiency rule 1).

mod ci_gate_test;
mod fleet_render_test;
mod job_env_test;
mod job_test;
mod lease_test;
mod outcome_test;
mod pipeline_test;
mod publish_queue_test;
mod release_system_test;
mod render_source_test;
mod restart_test;
mod rings_test;
mod safety_test;
