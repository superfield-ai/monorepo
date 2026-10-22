use clap::{CommandFactory, Parser};
use forgectl::{execute_command, Cli, Database};

fn add_from_args(args: &[&str]) -> Database {
    let cli = Cli::try_parse_from(args).expect("add-feature arguments parse");
    let mut db = Database::new();
    let outcome = execute_command(&mut db, cli.command, None, 0);
    assert!(outcome.is_dirty(), "add-feature should add the feature");
    db
}

#[test]
fn commas_in_prose_remain_in_one_item_and_one_checklist_obligation() {
    let criterion = "fork, exec, diff, and du are exposed";
    let step = "Run fork, exec, and diff checks";
    let db = add_from_args(&[
        "forgectl",
        "add-feature",
        "prose",
        "Describe a command set",
        "feature/prose",
        "--acceptance-criteria",
        criterion,
        "--test-plan",
        step,
    ]);
    let feature = &db.features["prose"];
    assert_eq!(feature.acceptance_criteria, [criterion]);
    assert_eq!(feature.test_plan, [step]);
    assert_eq!(feature.checklist.len(), 1);
    assert_eq!(feature.checklist[0].items.len(), 1);
    assert_eq!(feature.checklist[0].items[0].text, criterion);
}

#[test]
fn repeated_flags_append_one_item_each_in_order() {
    let db = add_from_args(&[
        "forgectl",
        "add-feature",
        "repeated",
        "Describe multiple obligations",
        "feature/repeated",
        "--acceptance-criteria",
        "first, with comma",
        "--acceptance-criteria",
        "second",
        "--test-plan",
        "test one, then inspect",
        "--test-plan",
        "test two",
    ]);
    let feature = &db.features["repeated"];
    assert_eq!(feature.acceptance_criteria, ["first, with comma", "second"]);
    assert_eq!(feature.test_plan, ["test one, then inspect", "test two"]);
    assert_eq!(feature.checklist[0].items.len(), 2);
}

#[test]
fn help_tells_callers_to_repeat_prose_flags() {
    let mut command = Cli::command();
    let add = command.find_subcommand_mut("add-feature").unwrap();
    let help = add.render_long_help().to_string();
    assert!(help.contains("Repeat the flag for multiple criteria"));
    assert!(help.contains("Repeat the flag for multiple steps"));
}
