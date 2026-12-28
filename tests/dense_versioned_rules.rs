//! Compare dense version selection on root and member axes with Explain.
use axiom_rules_engine::api::{
    ExecutionMode, ExecutionQuery, ExecutionRequest, OutputValue, execute_request,
};
use axiom_rules_engine::compile::{CompileError, CompiledProgramArtifact};
use axiom_rules_engine::dense::{
    DenseBatchSpec, DenseColumn, DenseCompileError, DenseCompiledProgram, DenseOutputValue,
    DenseRelationBatchSpec, DenseRelationKey,
};
use axiom_rules_engine::engine::EvalError;
use axiom_rules_engine::model::{DType, ScalarValue};
use axiom_rules_engine::rulespec::lower_rulespec_str;
use axiom_rules_engine::spec::{
    DatasetSpec, InputRecordSpec, IntervalSpec, JudgmentOutcomeSpec, PeriodKindSpec, PeriodSpec,
    RelationRecordSpec, ScalarValueSpec,
};
use chrono::NaiveDate;
use proptest::prelude::*;
use proptest::test_runner::{Config, RngAlgorithm, TestRng, TestRunner};
use std::collections::HashMap;

// Explain has no period axis. Check both lifetime executors against small
// histories whose reductions can be worked out by hand.
mod lifetime {
    use axiom_rules_engine::compile::CompiledProgramArtifact;
    use axiom_rules_engine::dense::{
        CalculationLifetimePlan, DenseBatchSpec, DenseColumn, DenseCompileError,
        DenseCompiledProgram, DenseExecutionResult, DenseOutputValue, SelectedVersion,
    };
    use axiom_rules_engine::engine::EvalError;
    use axiom_rules_engine::model::{Period, PeriodKind};
    use rust_decimal::Decimal;

    fn year(y: i32) -> Period {
        Period {
            kind: PeriodKind::TaxYear,
            start: format!("{y}-01-01").parse().unwrap(),
            end: format!("{y}-12-31").parse().unwrap(),
        }
    }

    fn history() -> Vec<DenseBatchSpec> {
        [8, 3, 9]
            .map(|pay| DenseBatchSpec {
                row_count: 1,
                inputs: [("pay".into(), DenseColumn::Integer(vec![pay]))].into(),
                relations: Default::default(),
            })
            .to_vec()
    }

    fn compile(
        old: &str,
        through: i32,
        new: &str,
        others: &[(&str, &str)],
    ) -> Result<DenseCompiledProgram, DenseCompileError> {
        let mut source = format!(
            r#"format: rulespec/v1
rules:
  - name: adjustment
    kind: derived
    entity: Worker
    dtype: Integer
    versions:
      - effective_from: '2024-01-01'
        effective_to: '{through}-12-31'
        formula: '{old}'
      - effective_from: '2026-01-01'
        formula: '{new}'
"#
        );
        for (name, formula) in others {
            source += &format!(
                "  - {{name: {name}, kind: derived, entity: Worker, dtype: Decimal, effective_from: 2024-01-01, formula: '{formula}'}}\n"
            );
        }
        let artifact = CompiledProgramArtifact::from_rulespec_str(&source).unwrap();
        DenseCompiledProgram::from_artifact(&artifact, Some("Worker"))
    }

    fn run(
        program: &DenseCompiledProgram,
        names: &[&str],
    ) -> [Result<DenseExecutionResult, EvalError>; 2] {
        let periods = [2024, 2025, 2026].map(year);
        let outputs = names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        [
            program.execute_lifetime(&periods, history(), &outputs),
            program.execute_lifetime_f64(&periods, history(), &outputs),
        ]
    }

    fn check(result: &DenseExecutionResult, name: &str, expected: i64) {
        match &result.outputs[name] {
            DenseOutputValue::Scalar(DenseColumn::Decimal(v)) => {
                assert_eq!(v, &[Decimal::from(expected)])
            }
            DenseOutputValue::Scalar(DenseColumn::Float(v)) => assert_eq!(v, &[expected as f64]),
            DenseOutputValue::Scalar(DenseColumn::Integer(v)) => assert_eq!(v, &[expected]),
            other => panic!("{name}: {other:?}"),
        }
    }

    #[test]
    fn observation_versions_inside_and_reference_version_outside() {
        let program = compile(
            "1",
            2025,
            "2",
            &[
                ("total", "sum_over_periods(pay * adjustment)"),
                ("plus", "total + adjustment"),
            ],
        )
        .unwrap();
        for result in run(&program, &["total", "plus"]) {
            let result = result.unwrap();
            check(&result, "total", 8 + 3 + 9 * 2);
            check(&result, "plus", 29 + 2);
        }
    }

    #[test]
    fn reduction_shape_must_agree_even_through_another_rule() {
        for (old, new) in [("sum_over_periods(pay)", "pay"), ("pay", "peak")] {
            let error = compile(old, 2025, new, &[("peak", "max_over_periods(pay)")]).unwrap_err();
            assert!(
                matches!(&error, DenseCompileError::Unsupported(reason)
                if reason == "versions of `adjustment` that differ in reducing over periods; use generic API execution"),
                "{error}"
            );
        }
    }

    #[test]
    fn only_the_older_version_nests_a_reduction() {
        let error = compile(
            "sum_over_periods(peak)",
            2025,
            "sum_over_periods(pay)",
            &[("peak", "max_over_periods(pay)")],
        )
        .unwrap_err();
        assert!(
            matches!(&error, DenseCompileError::NestedOverPeriods {
            outer: "sum_over_periods", inner: "max_over_periods", through: Some(rule),
        } if rule == "peak"),
            "{error}"
        );
    }

    const REDUCED: &str = "count_over_periods(credit) * 0 + adjustment";

    fn top_n(old: &str, through: i32, new: &str, count: &str) -> DenseCompiledProgram {
        compile(
            old,
            through,
            new,
            &[
                ("credit", "pay"),
                ("keep_count", count),
                ("selected", "sum_top_n_over_periods(pay, keep_count)"),
            ],
        )
        .unwrap()
    }

    #[test]
    fn top_n_compares_values_for_plain_and_reduced_counts() {
        for count in ["adjustment", REDUCED] {
            let varying = top_n("1", 2025, "2", count);
            let equal = top_n("2", 2025, "2", count);
            for result in run(&varying, &["selected"]) {
                assert!(matches!(
                    result.unwrap_err(),
                    EvalError::OverPeriodsTopNPeriodVarying { .. }
                ));
            }
            for result in run(&equal, &["selected"]) {
                check(&result.unwrap(), "selected", 9 + 8);
            }
        }
    }

    #[test]
    fn reduced_count_checks_versions_even_after_an_ordinary_read() {
        let program = top_n("1", 2025, "2", REDUCED);
        for result in run(&program, &["keep_count"]) {
            check(&result.unwrap(), "keep_count", 2);
        }
        for result in run(&program, &["keep_count", "selected"]) {
            assert!(matches!(
                result.unwrap_err(),
                EvalError::OverPeriodsTopNPeriodVarying { .. }
            ));
        }
        let gap = top_n("1", 2024, "1", REDUCED);
        for result in run(&gap, &["selected"]) {
            let error = result.unwrap_err();
            assert!(
                matches!(&error, EvalError::MissingDerivedFormulaVersion { derived, at }
                if derived == "adjustment" && *at == year(2025).start),
                "{error}"
            );
        }
    }

    #[test]
    fn a_versioned_count_can_itself_reduce() {
        // The ordinary value uses 2026. As the count, both versions must
        // agree after each has reduced the entire history.
        let program = compile(
            "count_over_periods(pay) - 2",
            2025,
            "count_over_periods(pay) - 1",
            &[("selected", "sum_top_n_over_periods(pay, adjustment)")],
        )
        .unwrap();
        for result in run(&program, &["adjustment"]) {
            check(&result.unwrap(), "adjustment", 2);
        }
        for result in run(&program, &["adjustment", "selected"]) {
            assert!(matches!(
                result.unwrap_err(),
                EvalError::OverPeriodsTopNPeriodVarying { .. }
            ));
        }
    }

    #[test]
    fn calculation_plan_keeps_the_original_middle_version() {
        let artifact = CompiledProgramArtifact::from_rulespec_str(
            r#"
format: rulespec/v1
rules:
  - name: total
    kind: derived
    entity: Worker
    dtype: Money
    versions:
      - effective_from: '2020-01-01'
        effective_to: '2026-12-31'
        formula: 'sum_over_periods(max_over_periods(pay))'
      - effective_from: '2027-01-01'
        effective_to: '2028-12-31'
        formula: 'sum_over_periods(pay) * 2'
      - effective_from: '2029-01-01'
        formula: 'sum_over_periods(pay) * 3'
"#,
        )
        .unwrap();
        let plan = CalculationLifetimePlan::from_artifact(&artifact, "Worker", year(2027)).unwrap();
        assert_eq!(
            plan.selected_versions(),
            &[SelectedVersion::Derived {
                name: "total".into(),
                id: artifact.program.derived[0].id.clone(),
                version_index: 1,
                effective_from: year(2027).start,
                effective_to: Some(year(2028).end),
            }]
        );
        let result = plan
            .execute(&[2024, 2025, 2026].map(year), history(), &["total".into()])
            .unwrap();
        check(&result, "total", (8 + 3 + 9) * 2);
    }
}

const HEADER: &str =
    "format: rulespec/v1\nunits:\n  - name: USD\n    kind: currency\n    minor_units: 0\nrules:\n";
const MEMBERS: &str = "  - name: members\n    kind: data_relation\n    data_relation:\n      arity: 2\n      arguments: [Person, Household]\n";
const FILTER: &str = r#"  - name: selected
    kind: derived_relation
    derived_relation:
      arity: 2
      source_relation: members
      entity: SelectedHousehold
      member_relation: selected_members
      slot_entities: [Person, Household]
    versions:
      - effective_from: 2000-01-01
        formula: eligible
"#;

fn rule(name: &str, entity: &str, dtype: &str, versions: &[(i32, Option<i32>, &str)]) -> String {
    let mut s =
        format!("  - name: {name}\n    kind: derived\n    entity: {entity}\n    dtype: {dtype}\n");
    if dtype == "Money" {
        s.push_str("    unit: USD\n");
    }
    s.push_str("    versions:\n");
    for (from, to, expr) in versions {
        s.push_str(&format!("      - effective_from: {from}-01-01\n"));
        if let Some(end) = to {
            s.push_str(&format!("        effective_to: {end}-12-31\n"));
        }
        s.push_str(&format!("        formula: |-\n          {expr}\n"));
    }
    s
}

fn annual(name: &str, expr: &str) -> String {
    rule(name, "Household", "Integer", &[(2000, None, expr)])
}

fn year(y: i32) -> PeriodSpec {
    PeriodSpec {
        kind: PeriodKindSpec::TaxYear,
        start: NaiveDate::from_ymd_opt(y, 1, 1).unwrap(),
        end: NaiveDate::from_ymd_opt(y, 12, 31).unwrap(),
    }
}

fn batch(rows: usize) -> DenseBatchSpec {
    DenseBatchSpec {
        row_count: rows,
        inputs: HashMap::new(),
        relations: HashMap::new(),
    }
}

fn with_members(offsets: Vec<usize>, inputs: HashMap<String, DenseColumn>) -> DenseBatchSpec {
    let mut b = batch(offsets.len() - 1);
    b.relations.insert(
        DenseRelationKey {
            name: "members".into(),
            current_slot: 1,
            related_slot: 0,
        },
        DenseRelationBatchSpec {
            offsets,
            inputs,
            ..Default::default()
        },
    );
    b
}

// Use dense's missing-input IDs for single-row cases and keep larger axes in ID order.
fn id(prefix: &str, index: usize) -> String {
    if index == 0 {
        prefix.into()
    } else {
        format!("{prefix}-{index:03}")
    }
}

fn records(
    entity: &str,
    entity_id: &str,
    row: usize,
    inputs: &HashMap<String, DenseColumn>,
    interval: &IntervalSpec,
    dataset: &mut DatasetSpec,
) {
    for (name, column) in inputs {
        let value = match column {
            DenseColumn::Integer(v) => ScalarValueSpec::Integer { value: v[row] },
            DenseColumn::Bool(v) => ScalarValueSpec::Bool { value: v[row] },
            _ => panic!("unsupported fixture input"),
        };
        dataset.inputs.push(InputRecordSpec {
            name: name.clone(),
            entity: entity.to_string(),
            entity_id: entity_id.into(),
            interval: interval.clone(),
            value,
        });
    }
}

struct Case {
    artifact: CompiledProgramArtifact,
    dense: DenseCompiledProgram,
}

impl Case {
    fn new(source: &str, entity: &str) -> Self {
        let artifact = CompiledProgramArtifact::from_rulespec_str(source).unwrap();
        let dense = DenseCompiledProgram::from_artifact(&artifact, Some(entity)).unwrap();
        Self { artifact, dense }
    }

    /// Make explain's records from the actual batch, including omitted columns.
    fn check(
        &self,
        period: PeriodSpec,
        b: DenseBatchSpec,
        output: &str,
    ) -> Result<Vec<ScalarValue>, EvalError> {
        let outputs = [output.to_string()];
        let interval = IntervalSpec {
            start: period.start,
            end: period.end,
        };
        let mut dataset = DatasetSpec::default();
        let mut queries = Vec::new();
        for row in 0..b.row_count {
            let entity = self.dense.root_entity();
            let entity_id = id(entity, row);
            let kind = if entity == "SelectedHousehold" {
                "Household"
            } else {
                entity
            };
            records(kind, &entity_id, row, &b.inputs, &interval, &mut dataset);
            for (key, rows) in &b.relations {
                for member in rows.offsets[row]..rows.offsets[row + 1] {
                    let person = id(&key.name, member);
                    records(
                        "Person",
                        &person,
                        member,
                        &rows.inputs,
                        &interval,
                        &mut dataset,
                    );
                    dataset.relations.push(RelationRecordSpec {
                        name: key.name.clone(),
                        tuple: vec![person, entity_id.clone()],
                        interval: interval.clone(),
                    });
                }
            }
            queries.push(ExecutionQuery {
                entity_id,
                period: period.clone(),
                assessment_date: None,
                outputs: outputs.to_vec(),
            });
        }
        let explain = execute_request(ExecutionRequest {
            mode: ExecutionMode::Explain,
            program: self.artifact.program.clone(),
            dataset,
            queries,
            relation_binding: Default::default(),
        });
        let p = period.to_model().unwrap();
        let decimal = self.dense.execute(&p, b.clone(), &outputs);
        let float = self.dense.execute_f64(&p, b, &outputs);
        let mut values = Vec::new();
        for result in [&decimal, &float] {
            match (&explain, result) {
                (Err(a), Err(b)) => {
                    assert_eq!(a.to_string(), b.to_string(), "{output} at {}", p.start)
                }
                (Ok(a), Ok(b)) => {
                    assert_eq!(a.results.len(), b.row_count);
                    values.clear();
                    for (row, expected) in a.results.iter().enumerate() {
                        match (&expected.outputs[output], &b.outputs[output]) {
                            (
                                OutputValue::Scalar { value, .. },
                                DenseOutputValue::Scalar(column),
                            ) => {
                                let value = value.to_model().unwrap();
                                let expected = value
                                    .as_decimal()
                                    .map(ScalarValue::Decimal)
                                    .unwrap_or(value);
                                let actual = column.scalar_value_at(row, &DType::Decimal);
                                assert_eq!(actual, expected, "{output} row {row} at {}", p.start);
                                values.push(actual);
                            }
                            (
                                OutputValue::Judgment { outcome, .. },
                                DenseOutputValue::Judgment(v),
                            ) => {
                                assert_eq!(JudgmentOutcomeSpec::from(v[row]), *outcome);
                                values.push(ScalarValue::Bool(v[row].is_holds()));
                            }
                            other => panic!("output kind mismatch: {other:?}"),
                        }
                    }
                }
                _ => panic!(
                    "{output} at {}: explain {explain:?}, dense {result:?}",
                    p.start
                ),
            }
        }
        decimal.map(|_| values)
    }
}

fn amount(n: i64) -> Vec<ScalarValue> {
    vec![ScalarValue::Decimal(n.into())]
}

fn gap(error: EvalError, name: &str, period: PeriodSpec) {
    assert!(
        matches!(&error,EvalError::MissingDerivedFormulaVersion{derived,at} if derived==name && *at==period.start),
        "{error:?}"
    );
}

fn allowance(entity: &str) -> String {
    rule(
        "allowance",
        entity,
        "Money",
        &[
            (2024, Some(2024), "base_amount"),
            (2026, None, "base_amount * 2 + extra"),
        ],
    )
}

fn amounts(extra: bool) -> HashMap<String, DenseColumn> {
    let mut inputs = HashMap::from([("base_amount".into(), DenseColumn::Integer(vec![100]))]);
    if extra {
        inputs.insert("extra".into(), DenseColumn::Integer(vec![5]));
    }
    inputs
}

#[test]
fn allowance_table_and_lazy_gap() {
    let case = Case::new(
        &format!(
            "{HEADER}{}{}",
            allowance("Household"),
            rule(
                "after_allowance",
                "Household",
                "Money",
                &[(
                    2020,
                    None,
                    "if wants_allowance: income - allowance else: income"
                )]
            )
        ),
        "Household",
    );
    let run = |y, flags: Vec<bool>, extra| {
        let mut b = batch(flags.len());
        b.inputs = amounts(extra);
        b.inputs.insert(
            "base_amount".into(),
            DenseColumn::Integer(vec![100; b.row_count]),
        );
        b.inputs.insert(
            "income".into(),
            DenseColumn::Integer(vec![1000; b.row_count]),
        );
        b.inputs
            .insert("wants_allowance".into(), DenseColumn::Bool(flags));
        case.check(year(y), b, "after_allowance")
    };
    assert_eq!(run(2024, vec![true], false).unwrap(), amount(900));
    gap(
        run(2025, vec![true], false).unwrap_err(),
        "allowance",
        year(2025),
    );
    assert_eq!(run(2025, vec![false], false).unwrap(), amount(1000));
    gap(
        run(2025, vec![false, true], false).unwrap_err(),
        "allowance",
        year(2025),
    );
    assert_eq!(run(2026, vec![true], true).unwrap(), amount(795));
    assert!(
        matches!(run(2026,vec![true],false),Err(EvalError::MissingInput{name,..}) if name=="extra")
    );
}

#[test]
fn dates_are_inclusive_and_latest_start_wins_regardless_of_order() {
    let source = format!(
        "{HEADER}{}",
        rule(
            "dated",
            "Household",
            "Integer",
            &[(2024, Some(2024), "24"), (2022, None, "22")]
        )
    );
    let case = Case::new(&source, "Household");
    let mut crossing = year(2021);
    crossing.end = year(2022).end;
    gap(
        case.check(crossing.clone(), batch(1), "dated").unwrap_err(),
        "dated",
        crossing,
    );
    for (day, n) in [
        (year(2022).start, 22),
        (year(2024).start, 24),
        (year(2024).end, 24),
        (year(2025).start, 22),
    ] {
        assert_eq!(
            case.check(
                PeriodSpec {
                    start: day,
                    end: day,
                    ..year(2024)
                },
                batch(1),
                "dated"
            )
            .unwrap(),
            amount(n)
        );
    }
}

#[test]
fn member_amounts_filters_and_shared_bodies_select_their_own_versions() {
    let mut source = format!(
        "{HEADER}{MEMBERS}{}{}{FILTER}{}",
        allowance("Person"),
        rule(
            "eligible",
            "Person",
            "Judgment",
            &[
                (2024, Some(2024), "allowance > 250"),
                (2026, None, "allowance > 200")
            ]
        ),
        rule(
            "selected_count",
            "SelectedHousehold",
            "Integer",
            &[(2000, None, "len(selected_members)")]
        )
    );
    for op in ["sum", "min", "max", "only"] {
        source.push_str(&rule(
            &format!("member_{op}"),
            "Household",
            "Money",
            &[(2000, None, &format!("{op}(members.allowance)"))],
        ));
    }
    source.push_str(&annual("counted", "count_where(members, eligible)"));
    let households = Case::new(&source, "Household");
    let selected = Case::new(&source, "SelectedHousehold");
    let people = Case::new(&source, "Person");
    let one = |extra| with_members(vec![0, 1], amounts(extra));
    let empty = || with_members(vec![0, 0], HashMap::new());
    for (y, n, extra) in [(2024, 100, false), (2026, 205, true)] {
        let mut person = batch(1);
        person.inputs = amounts(extra);
        assert_eq!(
            people.check(year(y), person.clone(), "allowance").unwrap(),
            amount(n)
        );
        assert_eq!(
            people.check(year(y), person, "eligible").unwrap(),
            vec![ScalarValue::Bool(extra)]
        );
    }
    for (case, name, old, new, missing) in [
        (&households, "member_sum", 100, 205, "allowance"),
        (&households, "member_min", 100, 205, "allowance"),
        (&households, "member_max", 100, 205, "allowance"),
        (&households, "member_only", 100, 205, "allowance"),
        (&households, "counted", 0, 1, "eligible"),
        (&selected, "selected_count", 0, 1, "eligible"),
    ] {
        assert_eq!(
            case.check(year(2024), one(false), name).unwrap(),
            amount(old)
        );
        gap(
            case.check(year(2025), one(false), name).unwrap_err(),
            missing,
            year(2025),
        );
        assert_eq!(
            case.check(year(2026), one(true), name).unwrap(),
            amount(new)
        );
        assert!(
            matches!(case.check(year(2026),one(false),name),Err(EvalError::MissingInput{name,..}) if name=="extra")
        );
        if matches!(name, "member_sum" | "counted" | "selected_count") {
            assert_eq!(case.check(year(2025), empty(), name).unwrap(), amount(0));
        }
    }
}

#[test]
fn a_filter_can_inline_the_current_households_version() {
    let source = format!(
        "{HEADER}{MEMBERS}{}{}{}",
        allowance("Household"),
        FILTER.replace("formula: eligible", "formula: allowance > 150"),
        rule(
            "size",
            "SelectedHousehold",
            "Integer",
            &[(2000, None, "len(selected_members)")]
        )
    );
    let case = Case::new(&source, "SelectedHousehold");
    let run = |y, extra| {
        let mut b = with_members(vec![0, 1], HashMap::new());
        b.relations.values_mut().next().unwrap().related_row_count = Some(1);
        b.inputs = amounts(extra);
        case.check(year(y), b, "size")
    };
    assert_eq!(run(2024, false).unwrap(), amount(0));
    gap(run(2025, false).unwrap_err(), "allowance", year(2025));
    assert_eq!(run(2026, true).unwrap(), amount(1));
}

#[test]
fn only_the_active_version_reads_its_parameter() {
    let parameters = r#"  - name: earlier
    kind: parameter
    dtype: Integer
    versions:
      - effective_from: 2024-01-01
        effective_to: 2024-12-31
        formula: '7'
  - name: later
    kind: parameter
    dtype: Integer
    versions:
      - effective_from: 2026-01-01
        formula: '12'
"#;
    let source = format!(
        "{HEADER}{parameters}{}",
        rule(
            "rate",
            "Household",
            "Integer",
            &[(2024, None, "earlier"), (2026, None, "later")]
        )
    );
    let case = Case::new(&source, "Household");
    assert_eq!(case.check(year(2024), batch(1), "rate").unwrap(), amount(7));
    assert_eq!(
        case.check(year(2026), batch(1), "rate").unwrap(),
        amount(12)
    );
}

#[test]
fn inactive_relation_is_still_required_at_binding() {
    let source = format!(
        "{HEADER}{MEMBERS}{}",
        rule(
            "size",
            "Household",
            "Integer",
            &[(2024, Some(2024), "len(members)"), (2026, None, "42")]
        )
    );
    let case = Case::new(&source, "Household");
    assert_eq!(
        case.check(year(2026), with_members(vec![0, 0], HashMap::new()), "size")
            .unwrap(),
        amount(42)
    );
    let p = year(2026).to_model().unwrap();
    for run in [
        DenseCompiledProgram::execute,
        DenseCompiledProgram::execute_f64,
    ] {
        assert!(
            matches!(run(&case.dense,&p,batch(1),&["size".into()]),Err(EvalError::UnknownRelation(name)) if name.starts_with("members::"))
        );
    }
}

#[test]
fn text_and_date_gaps_keep_the_type_of_the_unchosen_arm() {
    for (dtype, first, second, other) in [
        ("Text", r#""old""#, r#""new""#, r#""outside""#),
        ("Date", "period_start", "period_end", "period_end"),
    ] {
        let source = format!(
            "{HEADER}{}{}",
            rule(
                "dated",
                "Household",
                dtype,
                &[(2024, Some(2024), first), (2026, None, second)]
            ),
            rule(
                "choice",
                "Household",
                dtype,
                &[(2000, None, &format!("if flag: dated else: {other}"))]
            )
        );
        let case = Case::new(&source, "Household");
        for y in [2024, 2026] {
            case.check(year(y), batch(1), "dated").unwrap();
        }
        // An empty axis exposes the placeholder without any row reaching the gap.
        case.check(year(2025), batch(0), "dated").unwrap();
        let p = year(2025).to_model().unwrap();
        for run in [
            DenseCompiledProgram::execute,
            DenseCompiledProgram::execute_f64,
        ] {
            let result = run(&case.dense, &p, batch(0), &["dated".into()]).unwrap();
            assert!(matches!(
                (dtype, &result.outputs["dated"]),
                ("Text", DenseOutputValue::Scalar(DenseColumn::Text(_)))
                    | ("Date", DenseOutputValue::Scalar(DenseColumn::Date(_)))
            ));
        }
        let run = |flags: Vec<bool>| {
            let mut b = batch(flags.len());
            b.inputs.insert("flag".into(), DenseColumn::Bool(flags));
            case.check(year(2025), b, "choice")
        };
        run(vec![false, false]).unwrap();
        gap(run(vec![false, true]).unwrap_err(), "dated", year(2025));
    }
}

#[test]
fn both_versions_round_before_the_dependent_reads_them() {
    let rounded = rule(
        "rounded",
        "Household",
        "Money",
        &[(2024, None, "5 / 2"), (2026, None, "9 / 2")],
    )
    .replace("    unit: USD", "    unit: USD\n    rounding: half_up");
    let case = Case::new(
        &format!("{HEADER}{rounded}{}", annual("twice", "rounded * 2")),
        "Household",
    );
    for (y, n) in [(2024, 6), (2026, 10)] {
        assert_eq!(case.check(year(y), batch(1), "twice").unwrap(), amount(n));
    }
}

#[test]
fn cross_version_cycle_and_raw_mixed_kinds_are_refused() {
    let cycle = format!(
        "{HEADER}{}{}",
        rule(
            "early",
            "Household",
            "Integer",
            &[(2024, None, "late"), (2026, None, "1")]
        ),
        rule(
            "late",
            "Household",
            "Integer",
            &[(2024, None, "2"), (2026, None, "early")]
        )
    );
    let spec = lower_rulespec_str(&cycle).unwrap();
    let raw = spec.to_program().unwrap();
    assert!(matches!(
        CompiledProgramArtifact::compile(spec),
        Err(CompileError::CyclicDependency { .. })
    ));
    assert!(
        matches!(DenseCompiledProgram::from_program(&raw,Some("Household")),Err(DenseCompileError::Unsupported(reason)) if reason.contains("cyclic"))
    );
    let source = format!(
        "{HEADER}{MEMBERS}{}{}{}",
        allowance("Person"),
        rule("predicate", "Person", "Judgment", &[(2000, None, "1 > 0")]),
        annual("total", "sum(members.allowance)")
    );
    let mut raw = lower_rulespec_str(&source).unwrap().to_program().unwrap();
    let judgment = raw.derived["predicate"].versions[0].semantics.clone();
    raw.derived.get_mut("allowance").unwrap().versions[1].semantics = judgment;
    for entity in ["Person", "Household"] {
        assert!(
            matches!(DenseCompiledProgram::from_program(&raw,Some(entity)),Err(DenseCompileError::Unsupported(reason)) if reason.contains("allowance"))
        );
    }
}

/// Three to five rules, each with up to three independently dated formulas.
/// Disjoint three-year windows keep explicit ends legal. An open version
/// can take effect again after the next window closes.
#[test]
fn generated_versioned_chains_match_explain_through_2030() {
    let versions = prop::collection::vec((0..3i32, any::<bool>(), 1..20u8), 1..=3);
    let programs = prop::collection::vec(versions, 3..=5);
    TestRunner::new_with_rng(
        Config {
            cases: 64,
            failure_persistence: None,
            ..Config::default()
        },
        TestRng::from_seed(RngAlgorithm::ChaCha, &[36; 32]),
    )
    .run(&programs, |rules| {
        let mut source = format!("{HEADER}{MEMBERS}");
        let mut previous = String::new();
        for (i, windows) in rules.iter().enumerate() {
            let (entity, base) = match i {
                0 => ("Person", "income".to_owned()),
                1 => ("Household", format!("sum(members.{previous})")),
                _ => ("Household", previous.clone()),
            };
            let name = format!("value_{i}");
            let formulas = windows
                .iter()
                .map(|(_, _, n)| format!("{base} + {n}"))
                .collect::<Vec<_>>();
            let dates = windows
                .iter()
                .enumerate()
                .map(|(j, (offset, bounded, _))| {
                    let start = 2020 + 3 * j as i32;
                    (
                        start + offset,
                        bounded.then_some(start + 2),
                        formulas[j].as_str(),
                    )
                })
                .collect::<Vec<_>>();
            source.push_str(&rule(&name, entity, "Integer", &dates));
            previous = name;
        }
        let case = Case::new(&source, "Household");
        let b = with_members(
            vec![0, 2, 3],
            HashMap::from([("income".into(), DenseColumn::Integer(vec![2, 5, 11]))]),
        );
        for y in 2020..=2030 {
            if let Err(error) = case.check(year(y), b.clone(), &previous) {
                prop_assert!(
                    matches!(error, EvalError::MissingDerivedFormulaVersion { .. }),
                    "unexpected error: {error:?}"
                );
            }
        }
        Ok(())
    })
    .unwrap();
}

#[test]
fn nested_scan_reaches_a_reduction_only_in_an_older_dependency() {
    let source = format!(
        "{HEADER}{}{}",
        rule(
            "peak",
            "Household",
            "Integer",
            &[
                (2024, Some(2025), "max_over_periods(pay)"),
                (2026, None, "pay"),
            ]
        ),
        annual("total", "sum_over_periods(peak)")
    );
    let artifact = CompiledProgramArtifact::from_rulespec_str(&source).unwrap();
    let error = DenseCompiledProgram::from_artifact_for_outputs(
        &artifact,
        Some("Household"),
        &["total".to_owned()],
    )
    .unwrap_err();
    assert!(
        matches!(&error, DenseCompileError::NestedOverPeriods {
        through: Some(rule), inner: "max_over_periods", ..
    } if rule == "peak"),
        "{error}"
    );
}
