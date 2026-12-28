//! A derived rule with one version and no end date keeps its start date (#84).
//! Before the start, every execution path gives the missing-version error and
//! no value. From the start on, the answer is the one the engine gave when it
//! still dropped the date; [`without_versions`] rebuilds that older artifact.

use std::collections::HashMap;

use axiom_rules_engine::api::{
    ApiError, ExecutionMode, ExecutionQuery, ExecutionRequest, OutputValue, execute_request,
};
use axiom_rules_engine::compile::CompiledProgramArtifact;
use axiom_rules_engine::dense::{
    DenseBatchSpec, DenseColumn, DenseCompiledProgram, DenseOutputValue, DenseRelationBatchSpec,
    DenseRelationKey,
};
use axiom_rules_engine::engine::EvalError;
use axiom_rules_engine::model::{JudgmentOutcome, Period};
use axiom_rules_engine::spec::{
    DatasetSpec, InputRecordSpec, IntervalSpec, JudgmentOutcomeSpec, PeriodKindSpec, PeriodSpec,
    RelationRecordSpec, ScalarValueSpec,
};
use chrono::NaiveDate;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;

const START: &str = "2026-07-01";
const HOUSEHOLD: &str = "household-1";

fn date(value: &str) -> NaiveDate {
    value.parse().expect("test date")
}

fn day(value: &str) -> PeriodSpec {
    PeriodSpec {
        kind: PeriodKindSpec::Custom {
            name: "Day".to_string(),
        },
        start: date(value),
        end: date(value),
    }
}

fn model_day(value: &str) -> Period {
    day(value).to_model().expect("period converts")
}

fn compile(rulespec: &str) -> CompiledProgramArtifact {
    CompiledProgramArtifact::from_rulespec_str(rulespec).expect("RuleSpec module compiles")
}

/// The artifact that the engine compiled when it dropped the date of a rule
/// with one open version: `versions` is absent from the JSON.
fn without_versions(artifact: &CompiledProgramArtifact) -> CompiledProgramArtifact {
    let mut json = serde_json::to_value(artifact).expect("artifact serialises");
    for derived in json["program"]["derived"]
        .as_array_mut()
        .expect("derived rules")
    {
        derived
            .as_object_mut()
            .expect("derived rule is an object")
            .remove("versions");
    }
    CompiledProgramArtifact::from_json_str(&json.to_string()).expect("older artifact loads")
}

/// A value from any path, in one comparable form.
#[derive(Clone, Debug, PartialEq)]
enum Answer {
    Number(f64),
    Holds(bool),
}

type Outcome = Result<Answer, (String, NaiveDate)>;

fn missing_version(error: EvalError) -> (String, NaiveDate) {
    match error {
        EvalError::MissingDerivedFormulaVersion { derived, at } => (derived, at),
        other => panic!("expected a missing-version error, got {other:?}"),
    }
}

fn generic(
    artifact: &CompiledProgramArtifact,
    mode: ExecutionMode,
    dataset: &DatasetSpec,
    on: &str,
    output: &str,
) -> Outcome {
    let response = match execute_request(ExecutionRequest {
        mode,
        program: artifact.program.clone(),
        dataset: dataset.clone(),
        queries: vec![ExecutionQuery {
            assessment_date: None,
            entity_id: HOUSEHOLD.to_string(),
            period: day(on),
            outputs: vec![output.to_string()],
        }],
    }) {
        Ok(response) => response,
        Err(ApiError::Eval(error)) => return Err(missing_version(error)),
        Err(other) => panic!("unexpected error: {other:?}"),
    };
    Ok(match &response.results[0].outputs[output] {
        OutputValue::Scalar { value, .. } => Answer::Number(match value {
            ScalarValueSpec::Integer { value } => *value as f64,
            ScalarValueSpec::Decimal { value } => value.parse().expect("decimal"),
            other => panic!("expected a number, got {other:?}"),
        }),
        OutputValue::Judgment { outcome, .. } => {
            Answer::Holds(matches!(outcome, JudgmentOutcomeSpec::Holds))
        }
    })
}

fn dense_answer(value: &DenseOutputValue) -> Answer {
    match value {
        DenseOutputValue::Scalar(DenseColumn::Integer(values)) => Answer::Number(values[0] as f64),
        DenseOutputValue::Scalar(DenseColumn::Decimal(values)) => {
            Answer::Number(values[0].to_f64().expect("decimal fits f64"))
        }
        DenseOutputValue::Scalar(DenseColumn::Float(values)) => Answer::Number(values[0]),
        DenseOutputValue::Judgment(values) => Answer::Holds(values[0] == JudgmentOutcome::Holds),
        other => panic!("unexpected dense output: {other:?}"),
    }
}

fn dense(
    artifact: &CompiledProgramArtifact,
    entity: &str,
    batch: &DenseBatchSpec,
    on: &str,
    output: &str,
) -> Outcome {
    let plan = DenseCompiledProgram::from_artifact(artifact, Some(entity))
        .expect("one open version compiles densely");
    let outputs = [output.to_string()];
    let run = |result: Result<axiom_rules_engine::dense::DenseExecutionResult, EvalError>| {
        result
            .map(|result| dense_answer(&result.outputs[output]))
            .map_err(missing_version)
    };
    let decimal = run(plan.execute(&model_day(on), batch.clone(), &outputs));
    let float = run(plan.execute_f64(&model_day(on), batch.clone(), &outputs));
    assert_eq!(decimal, float, "dense modes agree on {output} at {on}");
    decimal
}

const HOUSEHOLD_RULES: &str = r#"
format: rulespec/v1
rules:
  - name: allowance
    kind: derived
    entity: Household
    dtype: Integer
    period: Day
    versions:
      - effective_from: 2026-07-01
        formula: income + 7
  - name: qualifies
    kind: derived
    entity: Household
    dtype: Judgment
    period: Day
    versions:
      - effective_from: 2026-07-01
        formula: income >= 40
  - name: reader
    kind: derived
    entity: Household
    dtype: Integer
    period: Day
    versions:
      - effective_from: 0001-01-01
        formula: "allowance * 2"
  - name: always
    kind: derived
    entity: Household
    dtype: Integer
    period: Day
    versions:
      - effective_from: 0001-01-01
        formula: income + 1
  - name: guarded
    kind: derived
    entity: Household
    dtype: Integer
    period: Day
    versions:
      - effective_from: 0001-01-01
        formula: |-
          if income > 1000: allowance
          else: 0
"#;

fn income_dataset() -> DatasetSpec {
    DatasetSpec {
        inputs: vec![InputRecordSpec {
            name: "income".to_string(),
            entity: "Household".to_string(),
            entity_id: HOUSEHOLD.to_string(),
            interval: IntervalSpec {
                start: date("0001-01-01"),
                end: date("9999-12-31"),
            },
            value: ScalarValueSpec::Integer { value: 50 },
        }],
        relations: Vec::new(),
    }
}

fn income_batch() -> DenseBatchSpec {
    DenseBatchSpec {
        row_count: 1,
        inputs: HashMap::from([("income".to_string(), DenseColumn::Integer(vec![50]))]),
        relations: HashMap::new(),
    }
}

/// Explain, fast and dense, in that order.
fn household_outcomes(
    artifact: &CompiledProgramArtifact,
    on: &str,
    output: &str,
) -> [(&'static str, Outcome); 3] {
    let dataset = income_dataset();
    [
        (
            "explain",
            generic(artifact, ExecutionMode::Explain, &dataset, on, output),
        ),
        (
            "fast",
            generic(artifact, ExecutionMode::Fast, &dataset, on, output),
        ),
        (
            "dense",
            dense(artifact, "Household", &income_batch(), on, output),
        ),
    ]
}

#[test]
fn compiled_artifact_keeps_the_date_of_one_open_version() {
    let artifact = compile(HOUSEHOLD_RULES);
    let json = serde_json::to_string(&artifact).expect("artifact serialises");
    let reloaded = CompiledProgramArtifact::from_json_str(&json).expect("artifact loads");
    for artifact in [&artifact, &reloaded] {
        let allowance = artifact
            .program
            .derived
            .iter()
            .find(|derived| derived.name == "allowance")
            .expect("allowance rule");
        assert_eq!(allowance.versions.len(), 1);
        assert_eq!(allowance.versions[0].effective_from, date(START));
        assert_eq!(allowance.versions[0].effective_to, None);
    }
}

#[test]
fn a_rule_gives_no_value_before_its_start() {
    let artifact = compile(HOUSEHOLD_RULES);
    for (output, dated_rule) in [
        ("allowance", "allowance"),
        ("qualifies", "qualifies"),
        ("reader", "allowance"),
    ] {
        for on in ["2026-06-30", "2020-01-01"] {
            for (path, outcome) in household_outcomes(&artifact, on, output) {
                assert_eq!(
                    outcome,
                    Err((dated_rule.to_string(), date(on))),
                    "{path}: {output} at {on}"
                );
            }
        }
    }
}

#[test]
fn a_rule_gives_the_same_value_as_before_from_its_start() {
    let artifact = compile(HOUSEHOLD_RULES);
    let older = without_versions(&artifact);
    for (output, expected) in [
        ("allowance", Answer::Number(57.0)),
        ("qualifies", Answer::Holds(true)),
        ("reader", Answer::Number(114.0)),
    ] {
        for on in [START, "2031-01-01"] {
            for artifact in [&artifact, &older] {
                for (path, outcome) in household_outcomes(artifact, on, output) {
                    assert_eq!(outcome, Ok(expected.clone()), "{path}: {output} at {on}");
                }
            }
        }
    }
}

#[test]
fn an_older_artifact_without_versions_loads_and_answers_as_before() {
    let older = without_versions(&compile(HOUSEHOLD_RULES));
    assert!(older.program.derived.iter().all(|d| d.versions.is_empty()));
    for (path, outcome) in household_outcomes(&older, "2020-01-01", "allowance") {
        assert_eq!(outcome, Ok(Answer::Number(57.0)), "{path}");
    }
}

#[test]
fn a_rule_that_starts_in_year_one_always_answers() {
    // The other rules of the entity start in 2026. They do not block this one,
    // because no path reaches them from the requested output.
    let artifact = compile(HOUSEHOLD_RULES);
    for on in ["0001-01-01", "1950-01-01", "2026-06-30", "2100-01-01"] {
        for (path, outcome) in household_outcomes(&artifact, on, "always") {
            assert_eq!(outcome, Ok(Answer::Number(51.0)), "{path} at {on}");
        }
    }
}

/// Explain evaluates only the branch that a household takes. On this release
/// line fast and dense evaluate both branches, so they refuse where explain
/// answers. They never give a value from a rule that is not in force.
#[test]
fn an_untaken_branch_before_the_start_never_gives_a_wrong_value() {
    let artifact = compile(HOUSEHOLD_RULES);
    let [(_, explain), (_, fast), (_, dense)] =
        household_outcomes(&artifact, "2026-06-30", "guarded");
    let refused = Err(("allowance".to_string(), date("2026-06-30")));
    assert_eq!(explain, Ok(Answer::Number(0.0)));
    assert_eq!(fast, explain);
    assert_eq!(dense, refused);
    for (path, outcome) in household_outcomes(&artifact, START, "guarded") {
        assert_eq!(outcome, Ok(Answer::Number(0.0)), "{path}");
    }
}

#[test]
fn a_formula_parameter_keeps_its_start_date() {
    let artifact = compile(
        r#"
format: rulespec/v1
rules:
  - name: rate
    kind: parameter
    dtype: Rate
    versions:
      - effective_from: 2026-07-01
        formula: 1 / 2
  - name: reader
    kind: derived
    entity: Household
    dtype: Decimal
    period: Day
    versions:
      - effective_from: 0001-01-01
        formula: income * rate
"#,
    );
    for (path, outcome) in household_outcomes(&artifact, "2026-06-30", "reader") {
        assert_eq!(
            outcome,
            Err(("rate".to_string(), date("2026-06-30"))),
            "{path}"
        );
    }
    for (path, outcome) in household_outcomes(&artifact, START, "reader") {
        assert_eq!(outcome, Ok(Answer::Number(25.0)), "{path}");
    }
}

#[test]
fn several_versions_and_end_dates_are_unchanged() {
    let header = "format: rulespec/v1\nrules:";
    let two_versions = r#"
  - name: two_versions
    kind: derived
    entity: Household
    dtype: Integer
    period: Day
    versions:
      - effective_from: 2025-01-01
        formula: income + 1
      - effective_from: 2026-01-01
        formula: income + 2
"#;
    let ended = r#"
  - name: ended
    kind: derived
    entity: Household
    dtype: Integer
    period: Day
    versions:
      - effective_from: 2025-01-01
        effective_to: 2025-12-31
        formula: income + 3
"#;
    let artifact = compile(&format!("{header}{two_versions}{ended}"));
    let dataset = income_dataset();
    for mode in [ExecutionMode::Explain, ExecutionMode::Fast] {
        let run = |on: &str, output: &str| generic(&artifact, mode.clone(), &dataset, on, output);
        let missing = |on: &str, output: &str| Err((output.to_string(), date(on)));
        assert_eq!(
            run("2024-12-31", "two_versions"),
            missing("2024-12-31", "two_versions")
        );
        assert_eq!(run("2025-06-01", "two_versions"), Ok(Answer::Number(51.0)));
        assert_eq!(run("2026-01-01", "two_versions"), Ok(Answer::Number(52.0)));
        assert_eq!(run("2024-12-31", "ended"), missing("2024-12-31", "ended"));
        assert_eq!(run("2025-12-31", "ended"), Ok(Answer::Number(53.0)));
        assert_eq!(run("2026-01-01", "ended"), missing("2026-01-01", "ended"));
    }
    // One rule per module, so that each shape causes its own refusal.
    for (name, rule) in [("two_versions", two_versions), ("ended", ended)] {
        let artifact = compile(&format!("{header}{rule}"));
        let error = DenseCompiledProgram::from_artifact(&artifact, Some("Household"))
            .expect_err("dense still refuses this rule")
            .to_string();
        assert!(
            error.contains(&format!("versioned derived formulas in `{name}`")),
            "unexpected error: {error}"
        );
    }
}

/// Dense inlines the rules that a relation reads instead of giving them a
/// column of their own. `{rule}` marks the start date of that rule.
fn relation_rules(dated_rule: &str) -> String {
    let mut module = r#"
format: rulespec/v1
rules:
  - name: member_of_household
    kind: data_relation
    data_relation:
      arity: 2
  - name: household_base_open
    kind: derived
    entity: Household
    dtype: Judgment
    versions:
      - effective_from: {household_base_open}
        formula: application_active
  - name: household_open
    kind: derived
    entity: Household
    dtype: Judgment
    versions:
      - effective_from: {household_open}
        formula: household_base_open
  - name: household_base_floor
    kind: derived
    entity: Household
    dtype: Integer
    versions:
      - effective_from: {household_base_floor}
        formula: "17"
  - name: household_floor
    kind: derived
    entity: Household
    dtype: Integer
    versions:
      - effective_from: {household_floor}
        formula: household_base_floor + 1
  - name: member_eligible
    kind: derived
    entity: Person
    dtype: Judgment
    versions:
      - effective_from: {member_eligible}
        formula: has_ssn
  - name: member_rank
    kind: derived
    entity: Person
    dtype: Integer
    versions:
      - effective_from: {member_rank}
        formula: age + 1
  - name: unit
    kind: derived_relation
    derived_relation:
      arity: 2
      source_relation: member_of_household
      entity: Unit
      member_relation: members
      slot_entities: [Person, Household]
    versions:
      - effective_from: 0001-01-01
        formula: member_of_household and household_open and member_eligible and member_rank >= household_floor
  - name: unit_size
    kind: derived
    entity: Unit
    dtype: Integer
    versions:
      - effective_from: 0001-01-01
        formula: len(members)
"#
    .to_string();
    for rule in INLINED_RULES {
        let start = if rule == dated_rule {
            START
        } else {
            "0001-01-01"
        };
        module = module.replace(&format!("{{{rule}}}"), start);
    }
    module
}

const INLINED_RULES: [&str; 6] = [
    "household_base_open",
    "household_open",
    "household_base_floor",
    "household_floor",
    "member_eligible",
    "member_rank",
];

fn relation_dataset() -> DatasetSpec {
    let interval = IntervalSpec {
        start: date("0001-01-01"),
        end: date("9999-12-31"),
    };
    let record = |name: &str, entity: &str, entity_id: &str, value| InputRecordSpec {
        name: name.to_string(),
        entity: entity.to_string(),
        entity_id: entity_id.to_string(),
        interval: interval.clone(),
        value,
    };
    let mut inputs = vec![record(
        "application_active",
        "Household",
        HOUSEHOLD,
        ScalarValueSpec::Bool { value: true },
    )];
    let mut relations = Vec::new();
    for (person, age) in [("person-1", 40), ("person-2", 10)] {
        inputs.push(record(
            "has_ssn",
            "Person",
            person,
            ScalarValueSpec::Bool { value: true },
        ));
        inputs.push(record(
            "age",
            "Person",
            person,
            ScalarValueSpec::Integer { value: age },
        ));
        relations.push(RelationRecordSpec {
            name: "member_of_household".to_string(),
            tuple: vec![person.to_string(), HOUSEHOLD.to_string()],
            interval: interval.clone(),
        });
    }
    DatasetSpec { inputs, relations }
}

fn relation_batch() -> DenseBatchSpec {
    DenseBatchSpec {
        row_count: 1,
        inputs: HashMap::from([(
            "application_active".to_string(),
            DenseColumn::Bool(vec![true]),
        )]),
        relations: HashMap::from([(
            DenseRelationKey {
                name: "member_of_household".to_string(),
                current_slot: 1,
                related_slot: 0,
            },
            DenseRelationBatchSpec {
                offsets: vec![0, 2],
                inputs: HashMap::from([
                    ("has_ssn".to_string(), DenseColumn::Bool(vec![true, true])),
                    ("age".to_string(), DenseColumn::Integer(vec![40, 10])),
                ]),
            },
        )]),
    }
}

#[test]
fn a_rule_read_through_a_relation_keeps_its_start_date() {
    let dataset = relation_dataset();
    let batch = relation_batch();
    for rule in INLINED_RULES {
        let artifact = compile(&relation_rules(rule));
        let older = without_versions(&artifact);
        let run = |artifact: &CompiledProgramArtifact, on: &str| {
            [
                generic(artifact, ExecutionMode::Explain, &dataset, on, "unit_size"),
                generic(artifact, ExecutionMode::Fast, &dataset, on, "unit_size"),
                dense(artifact, "Unit", &batch, on, "unit_size"),
            ]
        };
        for outcome in run(&artifact, "2026-06-30") {
            assert_eq!(
                outcome,
                Err((rule.to_string(), date("2026-06-30"))),
                "{rule}"
            );
        }
        for outcome in run(&artifact, START).into_iter().chain(run(&older, START)) {
            assert_eq!(outcome, Ok(Answer::Number(1.0)), "{rule}");
        }
    }
}

/// Dense evaluates a whole relation predicate, also for a relation without
/// members. Explain and fast stop at the operand that decides.
#[test]
fn only_dense_refuses_a_relation_rule_that_no_member_reaches() {
    let artifact = compile(&relation_rules("member_rank"));
    let on = "2026-06-30";

    let mut no_members = relation_dataset();
    no_members.relations.clear();
    let mut no_members_batch = relation_batch();
    for relation in no_members_batch.relations.values_mut() {
        relation.offsets = vec![0, 0];
        relation.inputs = HashMap::from([
            ("has_ssn".to_string(), DenseColumn::Bool(Vec::new())),
            ("age".to_string(), DenseColumn::Integer(Vec::new())),
        ]);
    }

    // The household is not open, so no member reaches `member_rank`.
    let mut closed = relation_dataset();
    for input in &mut closed.inputs {
        if input.name == "application_active" {
            input.value = ScalarValueSpec::Bool { value: false };
        }
    }
    let mut closed_batch = relation_batch();
    closed_batch.inputs.insert(
        "application_active".to_string(),
        DenseColumn::Bool(vec![false]),
    );

    for (case, dataset, batch) in [
        ("no members", no_members, no_members_batch),
        ("closed household", closed, closed_batch),
    ] {
        for mode in [ExecutionMode::Explain, ExecutionMode::Fast] {
            assert_eq!(
                generic(&artifact, mode.clone(), &dataset, on, "unit_size"),
                Ok(Answer::Number(0.0)),
                "{case}: {mode:?}"
            );
        }
        assert_eq!(
            dense(&artifact, "Unit", &batch, on, "unit_size"),
            Err(("member_rank".to_string(), date(on))),
            "{case}: dense"
        );
        assert_eq!(
            dense(&artifact, "Unit", &batch, START, "unit_size"),
            Ok(Answer::Number(0.0)),
            "{case}: dense from the start"
        );
    }
}

#[test]
fn lifetime_execution_checks_start_dates() {
    let module = |amount_start: &str, total_start: &str| {
        format!(
            r#"
format: rulespec/v1
rules:
  - name: period_amount
    kind: derived
    entity: Household
    dtype: Integer
    versions:
      - effective_from: {amount_start}
        formula: income + 1
  - name: total
    kind: derived
    entity: Household
    dtype: Integer
    versions:
      - effective_from: {total_start}
        formula: sum_over_periods(period_amount)
  - name: enough
    kind: derived
    entity: Household
    dtype: Judgment
    versions:
      - effective_from: {total_start}
        formula: sum_over_periods(period_amount) >= 100
"#
        )
    };
    let run = |rulespec: &str, output: &str| {
        let plan = DenseCompiledProgram::from_artifact(&compile(rulespec), Some("Household"))
            .expect("dense compilation succeeds");
        plan.execute_lifetime(
            &[model_day("2025-01-01"), model_day("2026-01-01")],
            vec![income_batch(), income_batch()],
            &[output.to_string()],
        )
        .map(|result| dense_answer(&result.outputs[output]))
        .map_err(missing_version)
    };
    for (output, expected) in [
        ("total", Answer::Number(102.0)),
        ("enough", Answer::Holds(true)),
    ] {
        // A rule inside a reduction is checked in each period.
        assert_eq!(
            run(&module("2026-01-01", "0001-01-01"), output),
            Err(("period_amount".to_string(), date("2025-01-01")))
        );
        // A rule outside a reduction is checked in the last period.
        assert_eq!(
            run(&module("0001-01-01", "2026-01-02"), output),
            Err((output.to_string(), date("2026-01-01")))
        );
        assert_eq!(
            run(&module("2025-01-01", "2026-01-01"), output),
            Ok(expected)
        );
    }
}

#[test]
fn rounding_still_applies_to_a_dated_rule() {
    let artifact = compile(
        r#"
format: rulespec/v1
rules:
  - name: benefit
    kind: derived
    entity: Household
    dtype: Money
    unit: USD
    period: Day
    rounding: half_up
    versions:
      - effective_from: 2026-07-01
        formula: income / 3
"#,
    );
    let expected = Answer::Number(Decimal::new(1667, 2).to_f64().expect("decimal fits f64"));
    for (path, outcome) in household_outcomes(&artifact, START, "benefit") {
        assert_eq!(outcome, Ok(expected.clone()), "{path}");
    }
}

const JUNE: &str = "2026-06-01";
const MODES: [ExecutionMode; 2] = [ExecutionMode::Explain, ExecutionMode::Fast];

fn query(id: &str, outputs: &[&str]) -> ExecutionQuery {
    ExecutionQuery {
        entity_id: id.into(),
        period: day(JUNE),
        outputs: outputs.iter().map(|s| s.to_string()).collect(),
        assessment_date: None,
    }
}

fn number(output: &OutputValue) -> f64 {
    match output {
        OutputValue::Scalar {
            value: ScalarValueSpec::Integer { value },
            ..
        } => *value as f64,
        OutputValue::Scalar {
            value: ScalarValueSpec::Decimal { value },
            ..
        } => value.parse().unwrap(),
        other => panic!("expected number, got {other:?}"),
    }
}

fn people(extra: &str) -> CompiledProgramArtifact {
    compile(&format!(
        r#"
format: rulespec/v1
rules:
  - name: people
    kind: data_relation
    data_relation: {{arity: 2}}
  - name: eligible
    kind: derived
    entity: Person
    dtype: Judgment
    versions:
      - effective_from: 2026-07-01
        formula: age >= 18
{extra}"#
    ))
}

fn person(age: i64) -> (DatasetSpec, DenseBatchSpec) {
    let mut data = relation_dataset();
    data.relations.truncate(1);
    data.relations[0].name = "people".into();
    data.inputs
        .retain(|i| i.entity_id == "person-1" && i.name == "age");
    data.inputs[0].value = ScalarValueSpec::Integer { value: age };
    let batch = DenseBatchSpec {
        row_count: 1,
        inputs: HashMap::new(),
        relations: HashMap::from([(
            DenseRelationKey {
                name: "people".into(),
                current_slot: 1,
                related_slot: 0,
            },
            DenseRelationBatchSpec {
                offsets: vec![0, 1],
                inputs: HashMap::from([("age".into(), DenseColumn::Integer(vec![age]))]),
            },
        )]),
    };
    (data, batch)
}

fn missing(name: &str) -> Outcome {
    Err((name.into(), date(JUNE)))
}

#[test]
fn mixed_households_fall_back_before_column_evaluation() {
    let a = people(
        r#"
  - name: count
    kind: derived
    entity: Household
    dtype: Integer
    versions: [{effective_from: 2025-01-01, formula: "count_where(people, eligible)"}]
  - name: constant
    kind: derived
    entity: Household
    dtype: Integer
    versions: [{effective_from: 2025-01-01, formula: "7"}]
"#,
    );
    let (data, mut batch) = person(40);
    for mode in MODES {
        let r = execute_request(ExecutionRequest {
            mode,
            program: a.program.clone(),
            dataset: data.clone(),
            queries: vec![query("empty", &["count"]), query(HOUSEHOLD, &["constant"])],
        })
        .unwrap();
        assert_eq!(r.metadata.actual_mode, ExecutionMode::Explain);
        assert_eq!(number(&r.results[0].outputs["count"]), 0.);
        assert_eq!(number(&r.results[1].outputs["constant"]), 7.);
    }
    batch.row_count = 2;
    batch.relations.values_mut().next().unwrap().offsets = vec![0, 0, 1];
    assert_eq!(
        dense(&a, "Household", &batch, JUNE, "count"),
        missing("eligible")
    );
}

#[test]
fn untaken_arms_and_boolean_operands_are_checked_before_period_end() {
    let a = compile(&format!(
        r#"{HOUSEHOLD_RULES}
  - name: other
    kind: derived
    entity: Household
    dtype: Integer
    versions:
      - effective_from: 2025-01-01
        formula: |-
          if income > 1: 7
          else: allowance
  - name: either
    kind: derived
    entity: Household
    dtype: Judgment
    versions: [{{effective_from: 2025-01-01, formula: "1 < 2 or qualifies"}}]
  - name: both
    kind: derived
    entity: Household
    dtype: Judgment
    versions: [{{effective_from: 2025-01-01, formula: "1 > 2 and qualifies"}}]
  - name: last_day
    kind: derived
    entity: Household
    dtype: Date
    versions: [{{effective_from: 2025-01-01, formula: period_end}}]
"#
    ));
    for (output, name, answer) in [
        ("other", "allowance", Answer::Number(7.)),
        ("both", "qualifies", Answer::Holds(false)),
        ("either", "qualifies", Answer::Holds(true)),
    ] {
        for mode in MODES {
            assert_eq!(
                generic(&a, mode, &income_dataset(), JUNE, output),
                Ok(answer.clone())
            );
        }
        assert_eq!(
            dense(&a, "Household", &income_batch(), JUNE, output),
            missing(name)
        );
    }
    let plan = DenseCompiledProgram::from_artifact(&a, Some("Household")).unwrap();
    let q = query(HOUSEHOLD, &["both", "guarded", "either", "last_day"]);
    for _ in 0..20 {
        for mode in MODES {
            let r = execute_request(ExecutionRequest {
                mode,
                program: a.program.clone(),
                dataset: income_dataset(),
                queries: vec![q.clone()],
            })
            .unwrap();
            assert_eq!(number(&r.results[0].outputs["guarded"]), 0.);
            assert_eq!(r.results[0].outputs.len(), 4);
            if r.metadata.requested_mode == ExecutionMode::Fast {
                assert!(r.metadata.fallback_reason.unwrap().contains("allowance"));
            }
        }
        assert_eq!(
            missing_version(
                plan.execute(&model_day(JUNE), income_batch(), &q.outputs)
                    .unwrap_err()
            ),
            ("allowance".into(), date(JUNE))
        );
    }
}

#[test]
fn excluded_person_does_not_need_a_future_grant() {
    let a = people(
        r#"
  - name: included
    kind: derived
    entity: Person
    dtype: Judgment
    versions: [{effective_from: 2025-01-01, formula: age < 18}]
  - name: grant
    kind: derived
    entity: Person
    dtype: Integer
    versions: [{effective_from: 2026-07-01, formula: "10"}]
  - name: total
    kind: derived
    entity: Household
    dtype: Integer
    versions: [{effective_from: 2025-01-01, formula: "sum_where(people, grant, included)"}]
"#,
    );
    let (data, batch) = person(40);
    for mode in MODES {
        assert_eq!(
            generic(&a, mode, &data, JUNE, "total"),
            Ok(Answer::Number(0.))
        );
    }
    assert_eq!(
        dense(&a, "Household", &batch, JUNE, "total"),
        missing("grant")
    );
}

#[test]
fn membership_follows_the_other_relations_filter() {
    let a = people(
        r#"
  - name: approved
    kind: derived_relation
    derived_relation: {arity: 2, source_relation: people, slot_entities: [Person, Household]}
    versions: [{effective_from: 2025-01-01, formula: people and eligible}]
  - name: selected
    kind: derived_relation
    derived_relation: {arity: 2, source_relation: people, slot_entities: [Person, Household]}
    versions: [{effective_from: 2025-01-01, formula: people and approved}]
  - name: count
    kind: derived
    entity: Household
    dtype: Integer
    versions: [{effective_from: 2025-01-01, formula: len(selected)}]
"#,
    );
    let (adult, batch) = person(40);
    let (child, august_batch) = person(10);
    for mode in MODES {
        assert_eq!(
            generic(&a, mode.clone(), &adult, JUNE, "count"),
            missing("eligible")
        );
        assert_eq!(
            generic(&a, mode, &child, "2026-08-01", "count"),
            Ok(Answer::Number(0.))
        );
    }
    assert_eq!(
        dense(&a, "Household", &batch, JUNE, "count"),
        missing("eligible")
    );
    // Known limit: dense treats even membership in another relation as true.
    assert_eq!(
        dense(&a, "Household", &august_batch, "2026-08-01", "count"),
        Ok(Answer::Number(1.))
    );
}

#[test]
fn rounded_filter_reaches_the_future_judgment() {
    let a = people(
        r#"
  - name: amount
    kind: derived
    entity: Person
    dtype: Money
    unit: USD
    rounding: half_up
    versions: [{effective_from: 2025-01-01, formula: 1 / 3}]
  - name: matches
    kind: derived
    entity: Person
    dtype: Judgment
    versions: [{effective_from: 2025-01-01, formula: amount <= 0.33 and eligible}]
  - name: alternative
    kind: derived
    entity: Person
    dtype: Judgment
    versions: [{effective_from: 2025-01-01, formula: age > 1 or eligible}]
  - name: count
    kind: derived
    entity: Household
    dtype: Integer
    versions: [{effective_from: 2025-01-01, formula: "count_where(people, matches)"}]
  - name: other
    kind: derived
    entity: Household
    dtype: Integer
    versions: [{effective_from: 2025-01-01, formula: "count_where(people, alternative)"}]
  - name: total
    kind: derived
    entity: Household
    dtype: Decimal
    versions: [{effective_from: 2025-01-01, formula: sum(people.amount)}]
"#,
    );
    let (data, batch) = person(40);
    for mode in MODES {
        assert_eq!(
            generic(&a, mode.clone(), &data, JUNE, "count"),
            missing("eligible")
        );
        assert_eq!(
            generic(&a, mode, &data, JUNE, "other"),
            Ok(Answer::Number(1.))
        );
    }
    for output in ["count", "other"] {
        assert_eq!(
            dense(&a, "Household", &batch, JUNE, output),
            missing("eligible")
        );
    }
    // Known limits when all rules apply: inlined values lose their rounding.
    let august = "2026-08-01";
    assert_eq!(
        generic(&a, ExecutionMode::Explain, &data, august, "count"),
        Ok(Answer::Number(1.))
    );
    assert_eq!(
        generic(&a, ExecutionMode::Fast, &data, august, "count"),
        Ok(Answer::Number(0.))
    );
    assert_eq!(
        dense(&a, "Household", &batch, august, "count"),
        Ok(Answer::Number(0.))
    );
    assert_eq!(
        generic(&a, ExecutionMode::Explain, &data, august, "total"),
        Ok(Answer::Number(0.33))
    );
    let plan = DenseCompiledProgram::from_artifact(&a, Some("Household")).unwrap();
    let r = plan
        .execute_f64(&model_day(august), batch, &["total".into()])
        .unwrap();
    assert_eq!(
        dense_answer(&r.outputs["total"]),
        Answer::Number(0.3333333333333333)
    );
}

#[test]
fn relation_versions_must_match_the_dense_plan() {
    let a = people(
        r#"
  - name: grant
    kind: derived
    entity: Person
    dtype: Integer
    versions:
      - {effective_from: 2025-01-01, effective_to: 2025-12-31, formula: "10"}
      - {effective_from: 2027-01-01, formula: "30"}
  - name: included
    kind: derived
    entity: Person
    dtype: Judgment
    versions:
      - {effective_from: 2025-01-01, formula: age > 50}
      - {effective_from: 2026-01-01, formula: age > 18}
  - name: total
    kind: derived
    entity: Household
    dtype: Integer
    versions: [{effective_from: 2025-01-01, formula: sum(people.grant)}]
  - name: count
    kind: derived
    entity: Household
    dtype: Integer
    versions: [{effective_from: 2025-01-01, formula: "count_where(people, included)"}]
"#,
    );
    let (data, batch) = person(40);
    let early = "2025-06-01";
    let late = "2027-06-01";
    for mode in MODES {
        for (on, output, expected) in [
            (early, "total", Ok(Answer::Number(10.))),
            (JUNE, "total", missing("grant")),
            (late, "total", Ok(Answer::Number(30.))),
            (early, "count", Ok(Answer::Number(0.))),
            (JUNE, "count", Ok(Answer::Number(1.))),
        ] {
            assert_eq!(generic(&a, mode.clone(), &data, on, output), expected);
        }
    }
    let plan = DenseCompiledProgram::from_artifact(&a, Some("Household")).unwrap();
    for (output, name) in [("total", "grant"), ("count", "included")] {
        let err = plan
            .execute(&model_day(early), batch.clone(), &[output.into()])
            .unwrap_err();
        assert!(
            matches!(err, EvalError::TypeMismatch(msg) if msg==format!("versioned derived formulas in `{name}`; use generic API execution"))
        );
    }
    assert_eq!(
        dense(&a, "Household", &batch, JUNE, "total"),
        missing("grant")
    );
    assert_eq!(
        dense(&a, "Household", &batch, late, "total"),
        Ok(Answer::Number(30.))
    );
    assert_eq!(
        dense(&a, "Household", &batch, JUNE, "count"),
        Ok(Answer::Number(1.))
    );
}

#[test]
fn only_active_and_reachable_formulas_affect_fast_mode() {
    let a = compile(&format!(
        r#"{HOUSEHOLD_RULES}
  - name: old_amount
    kind: derived
    entity: Household
    dtype: Integer
    versions: [{{effective_from: 2025-01-01, effective_to: 2025-12-31, formula: "10"}}]
  - name: new_amount
    kind: derived
    entity: Household
    dtype: Integer
    versions: [{{effective_from: 2026-01-01, formula: "30"}}]
  - name: benefit
    kind: derived
    entity: Household
    dtype: Integer
    versions:
      - {{effective_from: 2025-01-01, formula: old_amount}}
      - {{effective_from: 2026-01-01, formula: new_amount}}
"#
    ));
    for (artifact, output, expected) in [
        (a, "benefit", 30.),
        (compile(HOUSEHOLD_RULES), "always", 51.),
    ] {
        let mut q = query(HOUSEHOLD, &[output]);
        q.period = day("2026-01-01");
        let r = execute_request(ExecutionRequest {
            mode: ExecutionMode::Fast,
            program: artifact.program,
            dataset: income_dataset(),
            queries: vec![q],
        })
        .unwrap();
        assert_eq!(r.metadata.actual_mode, ExecutionMode::Fast);
        assert_eq!(r.metadata.fallback_reason, None);
        assert_eq!(number(&r.results[0].outputs[output]), expected);
    }
    for (_, result) in household_outcomes(&compile(HOUSEHOLD_RULES), JUNE, "always") {
        assert_eq!(result, Ok(Answer::Number(51.)));
    }
}

#[test]
fn lifetime_checks_both_paths_and_top_n() {
    let a = compile(
        r#"
format: rulespec/v1
rules:
  - name: rate
    kind: derived
    entity: Household
    dtype: Integer
    versions: [{effective_from: 2026-07-01, formula: "1"}]
  - name: total
    kind: derived
    entity: Household
    dtype: Integer
    versions: [{effective_from: 2025-01-01, formula: "rate * sum_over_periods(income * rate)"}]
  - name: best
    kind: derived
    entity: Household
    dtype: Integer
    versions: [{effective_from: 2025-01-01, formula: "sum_top_n_over_periods(income, rate)"}]
"#,
    );
    let plan = DenseCompiledProgram::from_artifact(&a, Some("Household")).unwrap();
    let periods = [model_day(JUNE), model_day(START)];
    for output in ["total", "best"] {
        for run in [
            DenseCompiledProgram::execute_lifetime,
            DenseCompiledProgram::execute_lifetime_f64,
        ] {
            let err = run(
                &plan,
                &periods,
                vec![income_batch(), income_batch()],
                &[output.into()],
            )
            .unwrap_err();
            assert_eq!(missing_version(err), ("rate".into(), date(JUNE)));
        }
    }
}

#[test]
fn plain_parameter_in_an_untaken_arm_causes_fallback() {
    let a = compile(
        r#"
format: rulespec/v1
rules:
  - name: rate
    kind: parameter
    dtype: Integer
    versions: [{effective_from: 2026-07-01, formula: "7"}]
  - name: guarded
    kind: derived
    entity: Household
    dtype: Integer
    versions:
      - effective_from: 2025-01-01
        formula: |-
          if income > 100: rate
          else: 0
  - name: last_day
    kind: derived
    entity: Household
    dtype: Date
    versions: [{effective_from: 2025-01-01, formula: period_end}]
"#,
    );
    for mode in MODES {
        for outputs in [vec!["guarded"], vec!["guarded", "last_day"]] {
            let r = execute_request(ExecutionRequest {
                mode: mode.clone(),
                program: a.program.clone(),
                dataset: income_dataset(),
                queries: vec![query(HOUSEHOLD, &outputs)],
            })
            .unwrap();
            assert_eq!(number(&r.results[0].outputs["guarded"]), 0.);
            assert_eq!(r.results[0].outputs.len(), outputs.len());
            if mode == ExecutionMode::Fast {
                assert!(r.metadata.fallback_reason.unwrap().contains("parameter"));
            }
        }
    }
}

#[test]
fn crossing_the_start_date_does_not_activate_a_rule() {
    let a = compile(HOUSEHOLD_RULES);
    let mut q = query(HOUSEHOLD, &["allowance"]);
    q.period = day("2026-06-25");
    q.period.end = date("2026-07-05");
    let expected = ("allowance".into(), q.period.start);
    for mode in MODES {
        let err = execute_request(ExecutionRequest {
            mode,
            program: a.program.clone(),
            dataset: income_dataset(),
            queries: vec![q.clone()],
        })
        .unwrap_err();
        let ApiError::Eval(error) = err else {
            panic!("{err:?}")
        };
        assert_eq!(missing_version(error), expected);
    }
    let plan = DenseCompiledProgram::from_artifact(&a, Some("Household")).unwrap();
    assert_eq!(
        missing_version(
            plan.execute(&q.period.to_model().unwrap(), income_batch(), &q.outputs)
                .unwrap_err()
        ),
        expected
    );
}
