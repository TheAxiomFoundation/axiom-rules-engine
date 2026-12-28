//! Compare two levels of dense relation batches with the same tuples in explain.

use axiom_rules_engine::api::{
    ApiError, CompiledExecutionRequest, ExecutionMode, ExecutionQuery, OutputValue,
    execute_compiled_request,
};
use axiom_rules_engine::compile::CompiledProgramArtifact;
use axiom_rules_engine::dense::{
    DenseBatchSpec, DenseColumn, DenseCompiledProgram, DenseExecutionResult, DenseOutputValue,
    DenseRelationBatchSpec, DenseRelationKey,
};
use axiom_rules_engine::engine::EvalError;
use axiom_rules_engine::spec::{
    DatasetSpec, InputRecordSpec, IntervalSpec, PeriodKindSpec, PeriodSpec, RelationRecordSpec,
    ScalarValueSpec,
};
use proptest::prelude::*;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use std::collections::HashMap;

fn month() -> PeriodSpec {
    PeriodSpec {
        kind: PeriodKindSpec::Month,
        start: "2026-01-01".parse().unwrap(),
        end: "2026-01-31".parse().unwrap(),
    }
}

fn interval() -> IntervalSpec {
    IntervalSpec {
        start: month().start,
        end: month().end,
    }
}

fn edge(data: &mut DatasetSpec, name: &str, member: &str, owner: &str) {
    data.relations.push(RelationRecordSpec {
        name: name.into(),
        tuple: vec![member.into(), owner.into()],
        interval: interval(),
    });
}

fn amount(data: &mut DatasetSpec, entity: &str, id: &str, name: &str, value: i64) {
    data.inputs.push(InputRecordSpec {
        name: name.into(),
        entity: entity.into(),
        entity_id: id.into(),
        interval: interval(),
        value: ScalarValueSpec::Integer { value },
    });
}

/// Flatten tuples separately at each occurrence of their owner. Keep a
/// missing column absent, including when a batch contains only empty rows.
fn relation_rows(
    data: &DatasetSpec,
    key: &DenseRelationKey,
    owners: &[&str],
) -> (DenseRelationBatchSpec, Vec<String>) {
    let mut rows = vec![];
    let mut offsets = vec![0];
    for &owner in owners {
        let mut members = data
            .relations
            .iter()
            .filter(|tuple| tuple.name == key.name && tuple.tuple[key.current_slot] == owner)
            .map(|tuple| tuple.tuple[key.related_slot].clone())
            .collect::<Vec<_>>();
        members.sort();
        rows.extend(members);
        offsets.push(rows.len());
    }
    let mut columns = HashMap::<String, Vec<i64>>::new();
    for id in &rows {
        for record in data.inputs.iter().filter(|input| &input.entity_id == id) {
            let ScalarValueSpec::Integer { value } = record.value else {
                unreachable!()
            };
            columns.entry(record.name.clone()).or_default().push(value);
        }
    }
    let inputs = columns
        .into_iter()
        .map(|(name, values)| {
            assert_eq!(values.len(), rows.len());
            (name, DenseColumn::Integer(values))
        })
        .collect();
    (
        DenseRelationBatchSpec {
            offsets,
            inputs,
            related_row_count: Some(rows.len()),
            ..Default::default()
        },
        rows,
    )
}

fn batch(dense: &DenseCompiledProgram, data: &DatasetSpec, roots: &[&str]) -> DenseBatchSpec {
    let mut relations = HashMap::new();
    for outer in dense
        .relations()
        .iter()
        .filter(|schema| schema.nested_in.is_none())
    {
        let (mut rows, ids) = relation_rows(data, &outer.key, roots);
        let owners = ids.iter().map(String::as_str).collect::<Vec<_>>();
        for inner in dense
            .relations()
            .iter()
            .filter(|schema| schema.nested_in.as_ref() == Some(&outer.key))
        {
            rows.nested.insert(
                inner.key.clone(),
                relation_rows(data, &inner.key, &owners).0,
            );
        }
        relations.insert(outer.key.clone(), rows);
    }
    DenseBatchSpec {
        row_count: roots.len(),
        inputs: HashMap::new(),
        relations,
    }
}

// Dense identifies missing related inputs by relation, explain by entity id.
fn error(error: EvalError) -> String {
    match error {
        EvalError::MissingInput {
            name,
            period_start,
            period_end,
            ..
        } => format!("missing {name} {period_start}..{period_end}"),
        other => other.to_string(),
    }
}

type Answer = Result<Vec<Decimal>, String>;

fn numbers(result: Result<DenseExecutionResult, EvalError>, name: &str) -> Answer {
    Ok(match &result.map_err(error)?.outputs[name] {
        DenseOutputValue::Scalar(DenseColumn::Decimal(values)) => values.clone(),
        DenseOutputValue::Scalar(DenseColumn::Integer(values)) => {
            values.iter().copied().map(Decimal::from).collect()
        }
        DenseOutputValue::Scalar(DenseColumn::Float(values)) => values
            .iter()
            .map(|v| v.to_string().parse().unwrap())
            .collect(),
        other => panic!("unexpected result {other:?}"),
    })
}

fn compare(
    artifact: &CompiledProgramArtifact,
    entity: &str,
    data: &DatasetSpec,
    roots: &[&str],
    name: &str,
    exact_f64: bool,
) -> Answer {
    compare_in(artifact, entity, data, roots, name, exact_f64, month())
}

fn compare_in(
    artifact: &CompiledProgramArtifact,
    entity: &str,
    data: &DatasetSpec,
    roots: &[&str],
    name: &str,
    exact_f64: bool,
    period: PeriodSpec,
) -> Answer {
    let outputs = [name.to_owned()];
    let dense =
        DenseCompiledProgram::from_artifact_for_outputs(artifact, Some(entity), &outputs).unwrap();
    let inputs = batch(&dense, data, roots);
    let expected: Answer = roots
        .iter()
        .map(|id| {
            let request = CompiledExecutionRequest {
                mode: ExecutionMode::Explain,
                dataset: data.clone(),
                queries: vec![ExecutionQuery {
                    entity_id: (*id).into(),
                    period: period.clone(),
                    outputs: outputs.to_vec(),
                    assessment_date: None,
                }],
                relation_binding: Default::default(),
                pins: vec![],
                interval_table_overrides: vec![],
            };
            match execute_compiled_request(artifact.clone(), request) {
                Ok(result) => match &result.results[0].outputs[name] {
                    OutputValue::Scalar {
                        value: ScalarValueSpec::Integer { value },
                        ..
                    } => Ok(Decimal::from(*value)),
                    OutputValue::Scalar {
                        value: ScalarValueSpec::Decimal { value },
                        ..
                    } => Ok(value.parse().unwrap()),
                    other => panic!("unexpected output {other:?}"),
                },
                Err(ApiError::Eval(e)) => Err(error(e)),
                Err(e) => panic!("{e}"),
            }
        })
        .collect();
    let period = period.to_model().unwrap();
    assert_eq!(
        numbers(dense.execute(&period, inputs.clone(), &outputs), name),
        expected,
        "{name}"
    );
    if exact_f64 {
        assert_eq!(
            numbers(dense.execute_f64(&period, inputs, &outputs), name),
            expected,
            "{name} f64"
        );
    }
    expected
}

fn values(expected: &[i64]) -> Answer {
    Ok(expected.iter().copied().map(Decimal::from).collect())
}

const BASE: &str = r#"format: rulespec/v1
rules:
  - name: withdrawals
    kind: data_relation
    data_relation: {arity: 2, arguments: [Withdrawal, Person]}
  - name: people
    kind: data_relation
    data_relation: {arity: 2, arguments: [Person, TaxUnit]}
"#;

fn rule(entity: &str, name: &str, dtype: &str, formula: &str) -> String {
    format!(
        "  - name: {name}\n    kind: derived\n    entity: {entity}\n    dtype: {dtype}\n    period: Month\n    versions:\n      - effective_from: '2026-01-01'\n        formula: |-\n          {}\n",
        formula.replace('\n', "\n          ")
    )
}

fn program(extra: &[(&str, &str, &str, &str)]) -> CompiledProgramArtifact {
    let mut source = BASE.to_owned();
    source.push_str(&rule(
        "Person",
        "withdrawals_added_up",
        "Decimal",
        "sum(withdrawals.withdrawn_amount)",
    ));
    source.push_str(&rule(
        "Person",
        "amount_left",
        "Decimal",
        "max(0, saved_amount - withdrawals_added_up)",
    ));
    source.push_str(&rule(
        "Person",
        "has_two",
        "Judgment",
        "len(withdrawals) == 2",
    ));
    source.push_str(&rule(
        "TaxUnit",
        "total_left",
        "Decimal",
        "sum(people.amount_left)",
    ));
    source.push_str(&rule(
        "TaxUnit",
        "persons_with_two",
        "Integer",
        "count_where(people, has_two)",
    ));
    for &(entity, name, dtype, formula) in extra {
        source.push_str(&rule(entity, name, dtype, formula));
    }
    CompiledProgramArtifact::from_rulespec_str(&source).unwrap()
}

fn returns() -> DatasetSpec {
    let mut data = DatasetSpec::default();
    for (person, owner, saved, amounts) in [
        ("p1", "A", 2000, vec![300, 400]),
        ("p2", "A", 1000, vec![900, 500]),
        ("p3", "B", 50, vec![]),
    ] {
        edge(&mut data, "people", person, owner);
        amount(&mut data, "Person", person, "saved_amount", saved);
        for (index, value) in amounts.into_iter().enumerate() {
            let id = format!("{person}-w{index}");
            edge(&mut data, "withdrawals", &id, person);
            amount(&mut data, "Withdrawal", &id, "withdrawn_amount", value);
        }
    }
    data
}

#[test]
fn withdrawal_table() {
    let artifact = program(&[]);
    let run = |data: &DatasetSpec, roots: &[&str], name| {
        compare(&artifact, "TaxUnit", data, roots, name, true)
    };
    let roots = &["A", "B", "C"];
    let mut data = returns();
    assert_eq!(run(&data, roots, "total_left"), values(&[1300, 50, 0]));
    assert_eq!(run(&data, roots, "persons_with_two"), values(&[2, 0, 0]));
    edge(&mut data, "people", "p1", "B");
    assert_eq!(run(&data, roots, "total_left"), values(&[1300, 1350, 0]));
    let mut data = returns();
    data.inputs.retain(|input| input.name != "withdrawn_amount");
    for ids in [roots.as_slice(), &["A"], &["B", "C", "A"]] {
        assert!(
            run(&data, ids, "total_left")
                .unwrap_err()
                .contains("missing withdrawn_amount")
        );
    }
    assert_eq!(run(&data, &["B", "C"], "total_left"), values(&[50, 0]));
}

#[test]
fn lazy_inner_sum() {
    let artifact = program(&[
        (
            "Person",
            "conditional",
            "Decimal",
            "if saved_amount < 100: sum(withdrawals.withdrawn_amount)\nelse: saved_amount",
        ),
        ("TaxUnit", "total", "Decimal", "sum(people.conditional)"),
    ]);
    let mut data = returns();
    data.inputs.retain(|input| input.name != "withdrawn_amount");
    assert_eq!(
        compare(&artifact, "TaxUnit", &data, &["A", "B"], "total", true),
        values(&[3000, 0])
    );
}

mod boundaries {
    use super::*;
    use axiom_rules_engine::dense::DenseCompileError;
    use axiom_rules_engine::model::Period;
    use axiom_rules_engine::spec::ProgramSpec;

    fn count(name: &str) -> Value {
        json!({"kind":"count_related", "relation":name, "current_slot":0, "related_slot":1})
    }

    fn sum(name: &str, value: Value) -> Value {
        json!({"kind":"sum_related", "relation":name, "current_slot":0, "related_slot":1, "value":value})
    }

    fn derived(name: &str) -> Value {
        json!({"kind":"derived", "name":name})
    }

    fn positive(expr: Value) -> Value {
        json!({"kind":"comparison", "op":"gt", "left":expr,
               "right":{"kind":"literal","value":{"kind":"integer","value":0}}})
    }

    fn compile(
        total: Value,
        per_person: Value,
        predicate: Value,
    ) -> Result<DenseCompiledProgram, DenseCompileError> {
        let spec: ProgramSpec = serde_json::from_value(json!({
            "relations":[
                {"name":"members","arity":2,"slot_entities":["Return","Person"]},
                {"name":"jobs","arity":2,"slot_entities":["Person","Job"]},
                {"name":"tasks","arity":2,"slot_entities":["Job","Task"]},
                {"name":"selected","arity":2,"slot_entities":["Return","Person"],
                 "derivation":{"source_relation":"members","current_slot":0,"related_slot":1,
                    "slot_entities":["Return","Person"],"predicate":predicate}},
                {"name":"paid","arity":2,"slot_entities":["Person","Job"],
                 "derivation":{"source_relation":"jobs","current_slot":0,"related_slot":1,
                    "slot_entities":["Person","Job"],"predicate":positive(json!({"kind":"input","name":"pay"}))}}
            ],
            "derived":[
                {"name":"total","entity":"Return","dtype":"integer","semantics":"scalar","expr":total},
                {"name":"size","entity":"Return","dtype":"integer","semantics":"scalar","expr":count("members")},
                {"name":"person_total","entity":"Person","dtype":"integer","semantics":"scalar","expr":per_person},
                {"name":"task_count","entity":"Job","dtype":"integer","semantics":"scalar","expr":count("tasks")}
            ]
        })).unwrap();
        DenseCompiledProgram::from_program(&spec.to_program().unwrap(), Some("Return"))
    }

    fn nested(expr: Value) -> Result<DenseCompiledProgram, DenseCompileError> {
        compile(
            sum("members", derived("person_total")),
            expr,
            positive(derived("size")),
        )
    }

    fn refused(result: Result<DenseCompiledProgram, DenseCompileError>, expected: &str) {
        let err = result.unwrap_err();
        assert!(
            matches!(&err,DenseCompileError::Unsupported(text) if text == expected),
            "{err}"
        );
    }

    #[test]
    fn refuses_a_third_level() {
        refused(
            nested(sum("jobs", derived("task_count"))),
            "aggregation over relation `tasks` nested inside a related expression",
        );
    }

    #[test]
    fn refuses_derived_inner_relations() {
        refused(
            nested(count("paid")),
            "aggregation over derived relation `paid` nested inside a related expression",
        );
    }

    #[test]
    fn refuses_aggregation_in_membership_predicate() {
        refused(
            compile(count("selected"), count("jobs"), positive(count("jobs"))),
            "aggregation over relation `jobs` nested inside a related expression",
        );
    }

    #[test]
    fn refuses_aggregation_in_membership_current_rule() {
        refused(
            compile(count("selected"), count("jobs"), positive(derived("size"))),
            "current-entity derived relation predicates cannot aggregate another relation",
        );
    }

    #[test]
    fn refuses_other_inner_aggregates_by_name() {
        for (kind, name) in [
            ("only_related", "aggregation"),
            ("single_related", "only"),
            ("extreme_related", "min"),
            ("extreme_related", "max"),
        ] {
            let mut expr = json!({"kind":kind, "relation":"jobs", "current_slot":0, "related_slot":1,
                           "value":{"kind":"input","name":"pay"}});
            if kind == "extreme_related" {
                expr["extreme"] = json!(name);
            }
            refused(
                nested(expr),
                &format!("{name} over relation `jobs` nested inside a related expression"),
            );
        }
    }

    fn key(name: &str) -> DenseRelationKey {
        DenseRelationKey {
            name: name.into(),
            current_slot: 0,
            related_slot: 1,
        }
    }

    // Two people in one return. No member column confirms their count.
    fn bind(people: Option<usize>, jobs: Option<DenseRelationBatchSpec>) -> Result<(), EvalError> {
        let program = nested(sum("jobs", json!({"kind":"input","name":"pay"}))).unwrap();
        let mut members = DenseRelationBatchSpec {
            offsets: vec![0, 2],
            related_row_count: people,
            ..Default::default()
        };
        if let Some(jobs) = jobs {
            members.nested.insert(key("jobs"), jobs);
        }
        // Deliberately malformed, but no rule reads this relation here.
        members
            .nested
            .insert(key("unread"), DenseRelationBatchSpec::default());
        let batch = DenseBatchSpec {
            row_count: 1,
            inputs: HashMap::new(),
            relations: HashMap::from([(key("members"), members)]),
        };
        let month = Period::month(2026, 1);
        let outputs = ["total".into()];
        let exact = program.execute(&month, batch.clone(), &outputs).map(|_| ());
        let floats = program.execute_f64(&month, batch, &outputs).map(|_| ());
        assert_eq!(
            exact.as_ref().err().map(ToString::to_string),
            floats.as_ref().err().map(ToString::to_string)
        );
        exact
    }

    fn jobs(offsets: &[usize], count: Option<usize>) -> DenseRelationBatchSpec {
        DenseRelationBatchSpec {
            offsets: offsets.into(),
            related_row_count: count,
            ..Default::default()
        }
    }

    #[test]
    fn inner_offsets_are_checked_against_the_number_of_people() {
        for (batch, expected) in [
            (
                jobs(&[0, 1], Some(1)),
                "`jobs` nested in `members` offsets must have length 3 (owner rows + 1)",
            ),
            (jobs(&[1, 1, 1], Some(1)), "offsets must start at 0"),
            (jobs(&[0, 2, 1], Some(1)), "offsets must be non-decreasing"),
            (
                jobs(&[0, 1, 1], Some(2)),
                "offsets end at 1 but related_row_count is 2",
            ),
            (jobs(&[0, 1, 1], None), "no related column was supplied"),
            (jobs(&[0, 0, usize::MAX], Some(usize::MAX)), "more than"),
        ] {
            let err = bind(Some(2), Some(batch)).unwrap_err();
            assert!(
                matches!(&err,EvalError::TypeMismatch(text) if text.contains("`jobs` nested in `members`") && text.contains(expected)),
                "{err}"
            );
        }
    }

    #[test]
    fn inner_columns_must_match_even_when_unread() {
        for name in ["pay", "unread"] {
            let mut batch = jobs(&[0, 1, 1], None);
            batch
                .inputs
                .insert(name.into(), DenseColumn::Integer(vec![1, 2]));
            let err = bind(Some(2), Some(batch)).unwrap_err();
            assert!(
                matches!(&err,EvalError::TypeMismatch(text) if text.contains(name) && text.contains("`jobs` nested in `members`") && text.contains("length 2")),
                "{err}"
            );
        }
    }

    #[test]
    fn nested_batch_is_required_only_when_read_and_never_confirms_its_owners() {
        let err = bind(Some(2), None).unwrap_err();
        assert!(
            matches!(&err,EvalError::UnknownRelation(text) if text.contains("members") && text.contains("jobs")),
            "{err}"
        );
        let empty = jobs(&[0, 0, 0], None);
        let err = bind(None, Some(empty.clone())).unwrap_err();
        assert!(
            matches!(&err,EvalError::TypeMismatch(text) if text.contains("members") && text.contains("no related column")),
            "{err}"
        );
        bind(Some(2), Some(empty)).unwrap();
    }
}

fn filtered_program() -> CompiledProgramArtifact {
    program(&[
        ("Withdrawal", "large", "Judgment", "withdrawn_amount >= 500"),
        ("Withdrawal", "doubled", "Decimal", "withdrawn_amount * 2"),
        (
            "Person",
            "eligible_sum",
            "Decimal",
            "sum_where(withdrawals, doubled, large)",
        ),
        (
            "Person",
            "large_count",
            "Integer",
            "count_where(withdrawals, large)",
        ),
        (
            "Person",
            "over_limit",
            "Judgment",
            "sum(withdrawals.withdrawn_amount) > 700",
        ),
        (
            "TaxUnit",
            "large_total",
            "Decimal",
            "sum(people.eligible_sum)",
        ),
        (
            "TaxUnit",
            "number_large",
            "Integer",
            "sum(people.large_count)",
        ),
        (
            "TaxUnit",
            "selected_savings",
            "Decimal",
            "sum_where(people, saved_amount, over_limit)",
        ),
        (
            "TaxUnit",
            "over_limit_count",
            "Integer",
            "count_where(people, over_limit)",
        ),
    ])
}

#[test]
fn filters_on_both_levels() {
    let artifact = filtered_program();
    for (name, total) in [
        ("large_total", 2800),
        ("number_large", 2),
        ("selected_savings", 1000),
        ("over_limit_count", 1),
    ] {
        assert_eq!(
            compare(
                &artifact,
                "TaxUnit",
                &returns(),
                &["A", "B", "C"],
                name,
                true
            ),
            values(&[total, 0, 0])
        );
    }
}

#[test]
fn thirds_are_summed_before_conversion_to_decimal() {
    let artifact = program(&[
        ("Withdrawal", "third", "Decimal", "withdrawn_amount / 3"),
        ("Person", "thirds", "Decimal", "sum(withdrawals.third)"),
        ("TaxUnit", "total", "Decimal", "sum(people.thirds)"),
    ]);
    let mut data = DatasetSpec::default();
    for person in ["x", "y", "z"] {
        edge(&mut data, "people", person, "A");
        let id = format!("w{person}");
        edge(&mut data, "withdrawals", &id, person);
        amount(&mut data, "Withdrawal", &id, "withdrawn_amount", 1);
    }
    assert_eq!(
        compare(&artifact, "TaxUnit", &data, &["A"], "total", false),
        values(&[1])
    );
}

#[test]
fn first_failing_member_and_first_failing_withdrawal_win() {
    let artifact = program(&[
        (
            "Withdrawal",
            "included",
            "Judgment",
            "withdrawn_amount < 500 or missing_filter > 0",
        ),
        (
            "Person",
            "filtered",
            "Decimal",
            "sum_where(withdrawals, missing_value, included)",
        ),
        ("TaxUnit", "total", "Decimal", "sum(people.filtered)"),
    ]);
    let mut data = returns();
    let first = |data: &DatasetSpec| {
        compare(&artifact, "TaxUnit", data, &["C", "B", "A"], "total", true).unwrap_err()
    };
    // Member one reaches the value. Member two fails in the filter.
    assert!(first(&data).contains("missing missing_value"));
    let set = |data: &mut DatasetSpec, id: &str, value| {
        data.inputs
            .iter_mut()
            .find(|record| record.entity_id == id)
            .unwrap()
            .value = ScalarValueSpec::Integer { value };
    };
    // A later filter failure in the same member cannot hide a value failure.
    set(&mut data, "p1-w1", 500);
    assert!(first(&data).contains("missing missing_value"));
    set(&mut data, "p1-w0", 500);
    set(&mut data, "p1-w1", 300);
    assert!(first(&data).contains("missing missing_filter"));
}

#[test]
fn inner_rule_before_commencement() {
    let mut data = returns();
    data.inputs.retain(|input| input.name != "saved_amount");
    let source = BASE.to_owned()
        + &rule("Withdrawal", "future", "Decimal", "withdrawn_amount")
            .replace("2026-01-01", "2026-02-01")
        + &rule(
            "Person",
            "future_total",
            "Decimal",
            "sum(withdrawals.future)",
        )
        + &rule("TaxUnit", "total", "Decimal", "sum(people.future_total)");
    let artifact = CompiledProgramArtifact::from_rulespec_str(&source).unwrap();
    assert!(
        compare(&artifact, "TaxUnit", &data, &["A"], "total", true)
            .unwrap_err()
            .contains("future")
    );
    assert_eq!(
        compare(&artifact, "TaxUnit", &data, &["B"], "total", true),
        values(&[0])
    );
}

const DATED: &str = r#"  - name: counted
    kind: derived
    entity: Withdrawal
    dtype: Decimal
    period: Month
    versions:
      - {effective_from: '2025-01-01', formula: old_amount}
      - {effective_from: '2026-07-01', formula: new_amount * 2}
  - name: used
    kind: derived
    entity: Person
    dtype: Decimal
    period: Month
    versions:
      - {effective_from: '2024-01-01', effective_to: '2024-12-31', formula: len(withdrawals)}
      - {effective_from: '2025-07-01', formula: sum(withdrawals.counted)}
"#;

/// A person's rule counts their withdrawals until the end of 2024 and sums
/// them from July 2025. The rule it sums changes in July 2026.
#[test]
fn versions_at_both_levels() {
    let source = BASE.to_owned()
        + DATED
        + &rule("TaxUnit", "total", "Decimal", "sum(people.used)")
            .replace("2026-01-01", "2020-01-01");
    let artifact = CompiledProgramArtifact::from_rulespec_str(&source).unwrap();
    for (start, end, total, reads_old_amount) in [
        ("2024-03-01", "2024-03-31", Some([3, 2]), false),
        ("2025-03-01", "2025-03-31", None, false),
        ("2025-08-01", "2025-08-31", Some([7, 3]), true),
        ("2026-08-01", "2026-08-31", Some([1500, 1400]), false),
    ] {
        let period = PeriodSpec {
            kind: PeriodKindSpec::Month,
            start: start.parse().unwrap(),
            end: end.parse().unwrap(),
        };
        let mut data = DatasetSpec::default();
        for (person, owner) in [("p", "A"), ("q", "A"), ("p", "B")] {
            edge(&mut data, "people", person, owner);
        }
        for (id, person, new, old) in [("w1", "p", 300, 1), ("w2", "p", 400, 2), ("w3", "q", 50, 4)]
        {
            edge(&mut data, "withdrawals", id, person);
            amount(&mut data, "Withdrawal", id, "new_amount", new);
            amount(&mut data, "Withdrawal", id, "old_amount", old);
        }
        let interval = IntervalSpec {
            start: period.start,
            end: period.end,
        };
        for edge in &mut data.relations {
            edge.interval = interval.clone();
        }
        for input in &mut data.inputs {
            input.interval = interval.clone();
        }
        let run = |data: &DatasetSpec, roots: &[&str]| {
            compare_in(
                &artifact,
                "TaxUnit",
                data,
                roots,
                "total",
                true,
                period.clone(),
            )
        };
        let mut without = data.clone();
        without.inputs.retain(|input| input.name != "old_amount");
        for (data, missing) in [(&data, false), (&without, reads_old_amount)] {
            // Return C has no people, so no version is read for it.
            assert_eq!(run(data, &["C"]), values(&[0]));
            match total {
                Some([a, b]) if !missing => {
                    assert_eq!(run(data, &["A", "B", "C"]), values(&[a, b, 0]));
                }
                _ => {
                    let expected = if missing {
                        "missing old_amount"
                    } else {
                        "derived `used` has no formula version"
                    };
                    for root in ["A", "B"] {
                        assert!(run(data, &[root]).unwrap_err().contains(expected));
                    }
                }
            }
        }
    }
}

// Use explicit slots for person-to-person relations and for the derived
// relation that shares its source's rows.
fn sum(name: &str, value: Value) -> Value {
    json!({"kind":"sum_related","relation":name,"current_slot":1,"related_slot":0,"value":value})
}

fn scalar(entity: &str, name: &str, expr: Value) -> Value {
    json!({"name":name,"entity":entity,"dtype":"decimal","unit":null,"semantics":"scalar","expr":expr})
}

fn compiled(relations: Vec<Value>, rules: Vec<Value>) -> CompiledProgramArtifact {
    CompiledProgramArtifact::compile(
        serde_json::from_value(json!({"relations":relations,"derived":rules})).unwrap(),
    )
    .unwrap()
}

#[test]
fn separate_relation_batches() {
    let outer = |name: &str| json!({"name":name,"arity":2,"slot_entities":["Person","Person"]});
    let payments = sum("payments", json!({"kind":"input","name":"paid"}));
    let gift = json!({"kind":"derived","name":"gifts"});
    let artifact = compiled(
        vec![
            outer("children"),
            outer("friends"),
            json!({"name":"payments","arity":2,"slot_entities":["Payment","Person"]}),
        ],
        vec![
            scalar("Person", "gifts", payments.clone()),
            scalar(
                "Person",
                "total",
                json!({"kind":"add","items":[payments,sum("children",gift.clone()),sum("friends",gift)]}),
            ),
        ],
    );
    let mut data = DatasetSpec::default();
    edge(&mut data, "children", "c", "r");
    edge(&mut data, "friends", "f", "r");
    for (owner, value) in [("r", 3), ("c", 20), ("f", 100)] {
        let id = format!("pay-{owner}");
        edge(&mut data, "payments", &id, owner);
        amount(&mut data, "Payment", &id, "paid", value);
    }
    let dense = DenseCompiledProgram::from_artifact(&artifact, Some("Person")).unwrap();
    let mut owners = vec![];
    for (index, schema) in dense.relations().iter().enumerate() {
        if schema.key.name == "payments" {
            if let Some(key) = &schema.nested_in {
                assert!(
                    dense.relations()[..index]
                        .iter()
                        .any(|prior| prior.key == *key && prior.nested_in.is_none())
                );
            }
            owners.push(schema.nested_in.as_ref().map(|key| key.name.as_str()));
        }
    }
    owners.sort();
    assert_eq!(owners, [None, Some("children"), Some("friends")]);
    assert_eq!(
        compare(&artifact, "Person", &data, &["r", "c"], "total", true),
        values(&[123, 20])
    );
}

#[test]
fn derived_outer_predicate_reads_a_member_rule() {
    let mut data = returns();
    data.inputs.retain(|input| input.name != "saved_amount");
    let saved = json!({"kind":"derived","name":"total_paid"});
    let artifact = compiled(
        vec![
            json!({"name":"people","arity":2,"slot_entities":["Person","TaxUnit"]}),
            json!({"name":"withdrawals","arity":2,"slot_entities":["Withdrawal","Person"]}),
            json!({"name":"selected","arity":2,"slot_entities":["Person","TaxUnit"],"derivation":{
                "source_relation":"people","current_slot":1,"related_slot":0,"slot_entities":["Person","TaxUnit"],
                "predicate":{"kind":"comparison","op":"gt","left":saved,"right":{"kind":"literal","value":{"kind":"integer","value":700}}}
            }}),
        ],
        vec![
            scalar(
                "Person",
                "total_paid",
                sum(
                    "withdrawals",
                    json!({"kind":"input","name":"withdrawn_amount"}),
                ),
            ),
            scalar(
                "TaxUnit",
                "total",
                json!({"kind":"add","items":[sum("selected",saved.clone()),sum("people",saved)]}),
            ),
        ],
    );
    let dense = DenseCompiledProgram::from_artifact(&artifact, Some("TaxUnit")).unwrap();
    assert_eq!(
        dense
            .relations()
            .iter()
            .filter(|s| s.key.name == "withdrawals")
            .count(),
        1
    );
    assert_eq!(
        compare(&artifact, "TaxUnit", &data, &["A", "B"], "total", true),
        values(&[3500, 0])
    );
}

#[test]
fn childrens_children() {
    let artifact = compiled(
        vec![json!({"name":"child","arity":2,"slot_entities":["Person","Person"]})],
        vec![
            scalar(
                "Person",
                "children",
                json!({"kind":"count_related","relation":"child","current_slot":1,"related_slot":0}),
            ),
            scalar(
                "Person",
                "grandchildren",
                sum("child", json!({"kind":"derived","name":"children"})),
            ),
        ],
    );
    let mut data = DatasetSpec::default();
    for (child, parent) in [("a", "r"), ("b", "r"), ("c", "a"), ("d", "a"), ("e", "b")] {
        edge(&mut data, "child", child, parent);
    }
    assert_eq!(
        compare(
            &artifact,
            "Person",
            &data,
            &["r", "a"],
            "grandchildren",
            true
        ),
        values(&[3, 0])
    );
}

#[test]
fn two_month_lifetime_sum() {
    let artifact = program(&[
        (
            "TaxUnit",
            "monthly",
            "Decimal",
            "sum(people.withdrawals_added_up)",
        ),
        (
            "TaxUnit",
            "lifetime",
            "Decimal",
            "sum_over_periods(monthly)",
        ),
    ]);
    let dense = DenseCompiledProgram::from_artifact_for_outputs(
        &artifact,
        Some("TaxUnit"),
        &["lifetime".into()],
    )
    .unwrap();
    let mut february = month();
    february.start = "2026-02-01".parse().unwrap();
    february.end = "2026-02-28".parse().unwrap();
    let periods = [month().to_model().unwrap(), february.to_model().unwrap()];
    let mut second = DatasetSpec::default();
    edge(&mut second, "people", "a", "A");
    edge(&mut second, "withdrawals", "w", "a");
    amount(&mut second, "Withdrawal", "w", "withdrawn_amount", 12);
    let interval = IntervalSpec {
        start: february.start,
        end: february.end,
    };
    for edge in &mut second.relations {
        edge.interval = interval.clone();
    }
    second.inputs[0].interval = interval;
    let roots = &["A", "B"];
    let first = returns();
    // Explain supplies the per-period totals. The lifetime reduction adds
    // 300 + 400 + 900 + 500 in January and 12 in February.
    for (data, expected, period) in [(&first, 2100, month()), (&second, 12, february)] {
        assert_eq!(
            compare_in(&artifact, "TaxUnit", data, roots, "monthly", true, period),
            values(&[expected, 0])
        );
    }
    let batches = vec![batch(&dense, &first, roots), batch(&dense, &second, roots)];
    let outputs = ["lifetime".into()];
    for result in [
        dense.execute_lifetime(&periods, batches.clone(), &outputs),
        dense.execute_lifetime_f64(&periods, batches, &outputs),
    ] {
        assert_eq!(numbers(result, "lifetime"), values(&[2112, 0]));
    }
}

proptest! {
    #![proptest_config(ProptestConfig {cases:48, rng_seed:proptest::test_runner::RngSeed::Fixed(359), ..ProptestConfig::default()})]
    #[test]
    fn generated_returns_match_explain(
        cases in prop::collection::vec(prop::collection::vec((0i64..2001, prop::collection::vec(0i64..1001,0..=5)),0..=5),0..=5),
        missing in any::<bool>()
    ) {
        let artifact=filtered_program();
        let mut data=DatasetSpec::default();
        let mut ids=vec![];
        for (r,people) in cases.into_iter().enumerate() {
            let owner=format!("r{r}");
            for (p,(saved,withdrawals)) in people.into_iter().enumerate() {
                let person=format!("{owner}-p{p}");
                edge(&mut data,"people",&person,&owner);
                amount(&mut data,"Person",&person,"saved_amount",saved);
                for (i,value) in withdrawals.into_iter().enumerate() {
                    let id=format!("{person}-w{i}");
                    edge(&mut data,"withdrawals",&id,&person);
                    if !missing {
                        amount(&mut data,"Withdrawal",&id,"withdrawn_amount",value);
                    }
                }
            }
            ids.push(owner);
        }
        let roots=ids.iter().map(String::as_str).collect::<Vec<_>>();
        for name in ["total_left","persons_with_two","large_total","number_large","selected_savings","over_limit_count"] {
            let answer=compare(&artifact,"TaxUnit",&data,&roots,name,true);
            if let Err(error)=answer {
                prop_assert!(missing && error.contains("missing withdrawn_amount"));
            }
        }
    }
}
