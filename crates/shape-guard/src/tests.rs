use serde::{Deserialize, Serialize};

use crate::assert_never_round_trips;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Arg {
    Literal(String),
    Reference,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Activity {
    Idle,
}

#[test]
#[should_panic(expected = "does not match the pattern it is listed under")]
fn a_sample_must_match_the_pattern_it_is_listed_under() {
    data_values!(
        Arg, None;
        Arg::Literal(..) => Arg::Reference,
        Arg::Reference => Arg::Reference,
    );
}

#[test]
#[should_panic(expected = "must not round-trip through strict serde")]
fn a_value_that_round_trips_is_not_accepted_as_unknown() {
    assert_never_round_trips(&Activity::Idle);
}

mod descriptor_rows {
    use crate::descriptor_rows::{ancestors, split_row, unparented_required, SnapshotRow};

    fn row<'a>(
        line: usize,
        kind: &'a str,
        path: &'a str,
        status: &'a str,
        origin: &'a str,
    ) -> SnapshotRow<'a> {
        SnapshotRow {
            line,
            kind,
            path,
            shape: "string",
            status,
            origin,
        }
    }

    #[test]
    fn ancestors_yield_dotted_prefixes_and_array_parents() {
        assert_eq!(ancestors("a"), Vec::<String>::new());
        assert_eq!(ancestors("a.b.c"), vec!["a.b", "a"]);
        assert_eq!(ancestors("a[].b"), vec!["a[]", "a"]);
        assert_eq!(ancestors("a.b[].c"), vec!["a.b[]", "a.b", "a"]);
    }

    #[test]
    fn split_row_reads_five_columns_only() {
        assert_eq!(
            split_row("runtime a.b string required baseline").expect("five columns"),
            ["runtime", "a.b", "string", "required", "baseline"]
        );
        assert_eq!(
            split_row("runtime a.b string required").unwrap_err(),
            "expected `<kind> <path> <shape> <status> <origin>`, found `runtime a.b string required`"
        );
        assert_eq!(
            split_row("runtime a.b string required baseline extra").unwrap_err(),
            "expected five columns, found `runtime a.b string required baseline extra`"
        );
    }

    #[test]
    fn a_new_parent_in_the_appended_slice_satisfies_c6() {
        let before = [row(1, "runtime", "a", "optional", "baseline")];
        let appended = [
            row(2, "runtime", "a.new", "optional", "new-v1"),
            row(3, "runtime", "a.new.x", "required", "new-v1"),
        ];
        assert_eq!(unparented_required(&before, &appended), None);
    }

    #[test]
    fn a_parent_path_in_before_does_not_satisfy_c6() {
        let before = [row(1, "runtime", "a.new", "optional", "other-v1")];
        let appended = [
            row(2, "runtime", "a.new", "optional", "new-v1"),
            row(3, "runtime", "a.new.x", "required", "new-v1"),
        ];
        let violation = unparented_required(&before, &appended).expect("C6 violation");
        assert_eq!(violation.line, 3);
    }

    #[test]
    fn before_rows_are_never_judged() {
        // A required row that was legitimate when it landed stays green:
        // only appended rows are judged.
        let before = [row(1, "runtime", "a.x", "required", "new-v1")];
        let appended = [row(2, "runtime", "a.y", "optional", "new-v1")];
        assert_eq!(unparented_required(&before, &appended), None);
    }

    #[test]
    fn the_parent_must_precede_and_match_kind_and_origin() {
        let before: [SnapshotRow<'_>; 0] = [];
        let after = [
            row(1, "runtime", "a.new.x", "required", "new-v1"),
            row(2, "runtime", "a.new", "optional", "new-v1"),
        ];
        assert!(unparented_required(&before, &after).is_some());
        let wrong_kind = [
            row(1, "manifest", "a.new", "optional", "new-v1"),
            row(2, "runtime", "a.new.x", "required", "new-v1"),
        ];
        assert!(unparented_required(&before, &wrong_kind).is_some());
        let wrong_origin = [
            row(1, "runtime", "a.new", "optional", "other-v1"),
            row(2, "runtime", "a.new.x", "required", "new-v1"),
        ];
        assert!(unparented_required(&before, &wrong_origin).is_some());
    }
}
