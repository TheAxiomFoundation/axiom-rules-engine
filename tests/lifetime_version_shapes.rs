//! Lifetime and per-period dense execution share version selection for
//! rules inlined on a related-entity axis.

use std::collections::HashMap;

use axiom_rules_engine::compile::CompiledProgramArtifact;
use axiom_rules_engine::dense::{
    DenseBatchSpec, DenseColumn, DenseCompileError, DenseCompiledProgram, DenseOutputValue,
    DenseRelationBatchSpec, DenseRelationKey,
};
use axiom_rules_engine::engine::EvalError;
use axiom_rules_engine::model::{DType, Period, PeriodKind};

fn year(year: i32) -> Period {
    Period {
        kind: PeriodKind::TaxYear,
        start: chrono::NaiveDate::from_ymd_opt(year, 1, 1).unwrap(),
        end: chrono::NaiveDate::from_ymd_opt(year, 12, 31).unwrap(),
    }
}

fn compile(module: &str, entity: &str) -> Result<DenseCompiledProgram, DenseCompileError> {
    let artifact = CompiledProgramArtifact::from_rulespec_str(module).unwrap();
    DenseCompiledProgram::from_artifact(&artifact, Some(entity))
}

/// `later` is the second formula of the "multiple" shape. It answers otherwise
/// than `formula`, so a wrong pick shows.
fn versions(formula: &str, later: &str, shape: &str) -> String {
    let first = format!(
        "    versions:\n      - effective_from: '2026-01-01'\n        formula: {formula}\n"
    );
    match shape {
        "open" => first,
        "bounded" => format!("{first}        effective_to: '2026-12-31'\n"),
        "multiple" => {
            format!("{first}      - effective_from: '2027-01-01'\n        formula: {later}\n")
        }
        other => panic!("unknown version shape: {other}"),
    }
}

fn root_module(shape: &str) -> String {
    format!(
        "format: rulespec/v1\nrules:\n  - name: dated\n    kind: derived\n    entity: Worker\n    dtype: Integer\n{}",
        versions("sum_over_periods(1)", "sum_over_periods(2)", shape)
    )
}

fn related_module(shape: &str, judgment: bool) -> String {
    let (dtype, formula, later, aggregate) = if judgment {
        (
            "Judgment",
            "amount > 0",
            "amount > 7",
            "count_where(member_of_household, dated)",
        )
    } else {
        (
            "Integer",
            "amount",
            "amount + 1",
            "sum(member_of_household.dated)",
        )
    };
    format!(
        "format: rulespec/v1\nrules:\n  - name: member_of_household\n    kind: data_relation\n    data_relation:\n      arity: 2\n      arguments: [Person, Household]\n  - name: dated\n    kind: derived\n    entity: Person\n    dtype: {dtype}\n{}  - name: annual\n    kind: derived\n    entity: Household\n    dtype: Integer\n    versions:\n      - effective_from: '2000-01-01'\n        formula: {aggregate}\n  - name: lifetime\n    kind: derived\n    entity: Household\n    dtype: Integer\n    versions:\n      - effective_from: '2000-01-01'\n        formula: sum_over_periods(annual)\n",
        versions(formula, later, shape)
    )
}

fn related_batch(has_member: bool) -> DenseBatchSpec {
    let amount = if has_member { vec![7] } else { vec![] };
    DenseBatchSpec {
        row_count: 1,
        inputs: HashMap::new(),
        relations: HashMap::from([(
            DenseRelationKey {
                name: "member_of_household".to_string(),
                current_slot: 1,
                related_slot: 0,
            },
            DenseRelationBatchSpec {
                offsets: vec![0, amount.len()],
                inputs: HashMap::from([("amount".to_string(), DenseColumn::Integer(amount))]),
                ..Default::default()
            },
        )]),
    }
}

fn assert_missing(error: EvalError, period: &Period) {
    assert!(
        matches!(
            error,
            EvalError::MissingDerivedFormulaVersion { ref derived, at }
                if derived == "dated" && at == period.start
        ),
        "unexpected error: {error:?}"
    );
}

#[test]
fn lifetime_and_per_period_share_bounded_and_multiple_version_selection() {
    for shape in ["open", "bounded", "multiple"] {
        let check = |program: &DenseCompiledProgram,
                     name: &str,
                     batch: DenseBatchSpec,
                     amounts: Option<(i64, i64)>| {
            let outputs = [name.to_string()];
            for period in [year(2026), year(2027)] {
                let after = period.start == year(2027).start;
                let amount = match amounts {
                    Some((_, later)) if after && shape == "multiple" => later,
                    Some((first, _)) => first,
                    None => 0,
                };
                let periods = std::slice::from_ref(&period);
                let results = if name == "annual" {
                    [
                        program.execute(&period, batch.clone(), &outputs),
                        program.execute_f64(&period, batch.clone(), &outputs),
                    ]
                } else {
                    [
                        program.execute_lifetime(periods, vec![batch.clone()], &outputs),
                        program.execute_lifetime_f64(periods, vec![batch.clone()], &outputs),
                    ]
                };
                for result in results {
                    if shape == "bounded" && after && amounts.is_some() {
                        assert_missing(result.unwrap_err(), &period);
                    } else {
                        let DenseOutputValue::Scalar(column) = &result.unwrap().outputs[name]
                        else {
                            panic!("expected a number for {name}");
                        };
                        assert_eq!(
                            column.scalar_value_at(0, &DType::Integer).as_decimal(),
                            Some(amount.into())
                        );
                    }
                }
            }
        };
        check(
            &compile(&root_module(shape), "Worker").unwrap(),
            "dated",
            DenseBatchSpec {
                row_count: 1,
                inputs: HashMap::new(),
                relations: HashMap::new(),
            },
            Some((1, 2)),
        );
        for judgment in [false, true] {
            let program = compile(&related_module(shape, judgment), "Household").unwrap();
            for name in ["annual", "lifetime"] {
                let amounts = if judgment { (1, 0) } else { (7, 8) };
                check(&program, name, related_batch(true), Some(amounts));
                check(&program, name, related_batch(false), None);
            }
        }
    }
}

fn assert_inlined_commencement(judgment: bool) {
    let program = compile(&related_module("open", judgment), "Household").unwrap();
    let early = year(2025);
    let on_time = year(2026);
    let annual = ["annual".to_string()];
    let lifetime = ["lifetime".to_string()];

    // The reduction reaches the same inlined Person rule that annual
    // dense execution reaches, so both numeric entry points must refuse.
    assert_missing(
        program
            .execute(&early, related_batch(true), &annual)
            .unwrap_err(),
        &early,
    );
    assert_missing(
        program
            .execute_lifetime(
                std::slice::from_ref(&early),
                vec![related_batch(true)],
                &lifetime,
            )
            .unwrap_err(),
        &early,
    );
    assert_missing(
        program
            .execute_lifetime_f64(
                std::slice::from_ref(&early),
                vec![related_batch(true)],
                &lifetime,
            )
            .unwrap_err(),
        &early,
    );

    // An empty related-row axis reaches no dated rule, even though the
    // household reaches its aggregate. Dates are checked lazily there too.
    program
        .execute_lifetime(
            std::slice::from_ref(&early),
            vec![related_batch(false)],
            &lifetime,
        )
        .unwrap();
    program
        .execute_lifetime_f64(
            std::slice::from_ref(&early),
            vec![related_batch(false)],
            &lifetime,
        )
        .unwrap();
    program
        .execute_lifetime(
            std::slice::from_ref(&on_time),
            vec![related_batch(true)],
            &lifetime,
        )
        .unwrap();
    program
        .execute_lifetime_f64(
            std::slice::from_ref(&on_time),
            vec![related_batch(true)],
            &lifetime,
        )
        .unwrap();
}

#[test]
fn lifetime_checks_inlined_scalar_only_for_reached_related_rows() {
    assert_inlined_commencement(false);
}

#[test]
fn lifetime_checks_inlined_judgment_only_for_reached_related_rows() {
    assert_inlined_commencement(true);
}
