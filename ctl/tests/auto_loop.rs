use crate::support;
use support::lib_helpers::*;

#[test]

fn an_unbounded_auto_loop_waits_out_a_refusal_that_a_bounded_one_reports() {
    assert!(
        !auto_loop_stops_here(0, CommandOutcome::refused()),
        "the daemon has to still be there when the trunk is cleaned"
    );

    assert!(
        auto_loop_stops_here(1, CommandOutcome::refused()),
        "a bounded run was asked for N ticks and has nothing left to do"
    );

    assert!(
        !auto_loop_stops_here(5, CommandOutcome::ok()),
        "a tick that worked never stops the loop"
    );

    // A failing gate on one feature says nothing about the next tick. The

    // fold still carries it out to the exit status.

    assert!(!auto_loop_stops_here(5, CommandOutcome::failed()));

    assert!(!auto_loop_stops_here(0, CommandOutcome::failed()));
}
