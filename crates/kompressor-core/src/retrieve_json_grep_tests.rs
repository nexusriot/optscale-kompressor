use super::{RetrieveRange, slice};

#[test]
fn grep_over_a_json_array_returns_the_matching_elements_not_the_whole_line() {
    let rows: Vec<serde_json::Value> = (0..600)
        .map(|i| serde_json::json!({"id": i, "name": format!("item-{i}"), "ok": i % 3 == 0}))
        .collect();
    let fragment = serde_json::to_string(&rows).unwrap();
    assert_eq!(fragment.lines().count(), 1, "stored as one line");
    let got = slice(
        &fragment,
        Some(&RetrieveRange::Grep {
            pattern: "\"id\":517,".into(),
            context: 0,
        }),
        32_768,
    );
    let content = got.content.unwrap();
    assert_eq!(content, r#"{"id":517,"name":"item-517","ok":false}"#);

    let got = slice(
        &fragment,
        Some(&RetrieveRange::Grep {
            pattern: "\"id\":517,".into(),
            context: 1,
        }),
        32_768,
    );
    assert_eq!(
        got.content.unwrap().lines().count(),
        3,
        "one neighbour each side"
    );
}

#[test]
fn a_fragment_that_is_not_a_json_array_is_grepped_by_line_as_before() {
    let got = slice(
        "alpha\n[not json\nbeta alpha",
        Some(&RetrieveRange::Grep {
            pattern: "alpha".into(),
            context: 0,
        }),
        1000,
    );
    assert_eq!(got.content.unwrap(), "alpha\nbeta alpha");
}
