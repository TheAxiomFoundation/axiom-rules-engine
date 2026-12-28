"""Per-person withdrawals in a batch of returns."""

from dataclasses import replace

import numpy as np
import pytest
from axiom_rules_engine import CompiledDenseProgram
from axiom_rules_engine.dense import DenseRelationBatch, NativeCompiledDenseProgram

pytestmark = pytest.mark.skipif(
    NativeCompiledDenseProgram is None,
    reason="axiom_rules_engine_dense extension is not built",
)

MODULE = """\
format: rulespec/v1
rules:
  - name: withdrawal_of_the_person
    kind: data_relation
    data_relation: {arity: 2, arguments: [Withdrawal, Person]}
  - name: person_on_the_return
    kind: data_relation
    data_relation: {arity: 2, arguments: [Person, TaxUnit]}
  - name: withdrawals_added_up
    kind: derived
    entity: Person
    dtype: Integer
    versions:
      - effective_from: 2026-01-01
        formula: sum(withdrawal_of_the_person.withdrawn_amount)
  - name: amount_left
    kind: derived
    entity: Person
    dtype: Integer
    versions:
      - effective_from: 2026-01-01
        formula: max(0, saved_amount - withdrawals_added_up)
  - name: has_two_withdrawals
    kind: derived
    entity: Person
    dtype: Judgment
    versions:
      - effective_from: 2026-01-01
        formula: len(withdrawal_of_the_person) == 2
  - name: total_left
    kind: derived
    entity: TaxUnit
    dtype: Integer
    versions:
      - effective_from: 2026-01-01
        formula: sum(person_on_the_return.amount_left)
  - name: persons_with_two_withdrawals
    kind: derived
    entity: TaxUnit
    dtype: Integer
    versions:
      - effective_from: 2026-01-01
        formula: count_where(person_on_the_return, has_two_withdrawals)
"""

PEOPLE = "us:policies/tests/nested#relation.person_on_the_return:1:0"
WITHDRAWALS = "us:policies/tests/nested#relation.withdrawal_of_the_person:1:0"
COUNT = "persons_with_two_withdrawals"
PERIOD = {"period_kind": "month", "start": "2026-01-01", "end": "2026-01-31"}


@pytest.fixture(scope="module")
def programs(tmp_path_factory):
    root = (tmp_path_factory.mktemp("dense") / "rulespec-us").resolve()
    path = root / "us/policies/tests/nested.yaml"
    path.parent.mkdir(parents=True)
    path.write_text(MODULE, encoding="utf-8")
    return tuple(
        CompiledDenseProgram.from_file(
            path, rulespec_roots=[root], entity="TaxUnit", outputs=outputs
        )
        for outputs in (None, [COUNT])
    )


def test_nested_schema(programs):
    program, _ = programs
    people, withdrawals = program.relations
    assert (people.key, people.nested_in) == (PEOPLE, None)
    assert (withdrawals.key, withdrawals.nested_in) == (WITHDRAWALS, PEOPLE)
    assert people.related_inputs == ("saved_amount",)
    assert withdrawals.related_inputs == ("withdrawn_amount",)


@pytest.fixture(params=["execute", "execute_f64"])
def run(request):
    def execute(program, batch):
        result = getattr(program, request.param)(
            **PERIOD, inputs={}, relations={PEOPLE: batch}
        )
        return result["outputs"]

    return execute


def people(offsets, saved, withdrawals):
    return DenseRelationBatch(
        np.array(offsets),
        {"saved_amount": np.array(saved, dtype=np.int64)},
        nested={WITHDRAWALS: withdrawals},
    )


def test_returns_and_repeated_person(programs, run):
    program, _ = programs
    inner = DenseRelationBatch(
        np.array([0, 2, 4, 4]), {"withdrawn_amount": np.array([300, 400, 900, 500])}
    )
    results = run(program, people([0, 2, 3, 3], [2000, 1000, 50], inner))
    np.testing.assert_array_equal(results["total_left"], [1300, 50, 0])
    np.testing.assert_array_equal(results[COUNT], [2, 0, 0])

    repeated = DenseRelationBatch(
        np.array([0, 2, 4, 4, 6]),
        {"withdrawn_amount": np.array([300, 400, 900, 500, 300, 400])},
    )
    results = run(program, people([0, 2, 4, 4], [2000, 1000, 50, 2000], repeated))
    np.testing.assert_array_equal(results["total_left"], [1300, 1350, 0])


def test_missing_inner_input(programs, run):
    program, _ = programs
    inner = DenseRelationBatch(np.array([0, 2, 4, 4]), {}, related_row_count=4)
    with pytest.raises(RuntimeError, match="missing input `withdrawn_amount`"):
        run(program, people([0, 2, 3, 3], [2000, 1000, 50], inner))
    empty = DenseRelationBatch(np.array([0, 0]), {})
    results = run(program, people([0, 1, 1], [50], empty))
    np.testing.assert_array_equal(results["total_left"], [50, 0])


def test_missing_inner_batch(programs, run):
    program, _ = programs
    with pytest.raises(
        ValueError, match=f"missing dense relation batch .*{WITHDRAWALS}.*{PEOPLE}"
    ):
        run(program, DenseRelationBatch(np.array([0, 0]), {}))


def test_unread_inner_column_uses_person_count(programs, run):
    _, count_only = programs
    # One return, two people and four withdrawals. The unread column is
    # checked even though the stated count already confirms the offsets.
    for size in (4, 3):
        inner = DenseRelationBatch(
            np.array([0, 2, 4]), {"unused": np.zeros(size)}, related_row_count=4
        )
        batch = DenseRelationBatch(
            np.array([0, 2]), {}, related_row_count=2, nested={WITHDRAWALS: inner}
        )
        if size == 4:
            np.testing.assert_array_equal(run(count_only, batch)[COUNT], [2])
        else:
            with pytest.raises(
                RuntimeError, match="`unused`.*length 3.*row count is 4"
            ):
                run(count_only, batch)


def test_inner_batch_does_not_confirm_person_count(programs, run):
    _, count_only = programs
    inner = DenseRelationBatch(np.array([0, 2, 4]), {}, related_row_count=4)
    batch = DenseRelationBatch(np.array([0, 2]), {}, nested={WITHDRAWALS: inner})
    with pytest.raises(RuntimeError, match="person_on_the_return.*no related column"):
        run(count_only, batch)
    confirmed = replace(batch, related_row_count=2)
    np.testing.assert_array_equal(run(count_only, confirmed)[COUNT], [2])
