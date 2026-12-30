#![cfg(feature = "contingency")]

use std::sync::Arc;

use powerio::{
    BranchSusceptanceFormula, ComponentId, DcPfSolution, Source, Termination,
};
use powerio_prob::{
    ContingencyId, DcContingencyAction, DcContingencyDefinition, DcContingencyFailure,
    DcContingencyFailureKind, DcContingencyInstance, DcContingencyOutcome,
    DcContingencyReport, DcContingencyResult, DcPfInstance,
};
use powerio_tx::HvdcTreatment;
use tellegen::contingency::{
    DcModel,
    assembly::dc_pf,
    basis::committed_injection,
};

const CASE9: &[u8] = include_bytes!("data/case9.m");
const FORMULA: BranchSusceptanceFormula =
    BranchSusceptanceFormula::SeriesSusceptanceNoPhaseShift;

fn base_instance() -> DcPfInstance {
    let source = Source::from_memory("case9.m", CASE9.to_vec()).unwrap();
    let parsed = powerio::parse(source).unwrap();
    let module = tellegen::ir::balanced_module(parsed).unwrap();
    DcPfInstance::from_network_with_hvdc(
        module.value().clone(),
        HvdcTreatment::FixedInjection,
    )
    .unwrap()
    .with_branch_susceptance_formula(FORMULA)
}

fn branch_id(instance: &DcPfInstance, from: usize, to: usize) -> ComponentId {
    let branch = instance
        .network()
        .branches()
        .iter()
        .find(|branch| {
            (branch.from.0 == from && branch.to.0 == to)
                || (branch.from.0 == to && branch.to.0 == from)
        })
        .unwrap_or_else(|| panic!("case9 has no branch between buses {from} and {to}"));
    ComponentId::new("branch", branch.uid.as_deref().unwrap()).unwrap()
}

/// Run Tellegen against the exact prepared PowerIO instance and return a
/// PowerIO solution that owns that same Arc. No network is reconstructed.
fn connected_component_count(model: &DcModel) -> usize {
    let mut adjacency = vec![Vec::<usize>::new(); model.n];
    for (&from, &to) in model.br_from.iter().zip(&model.br_to) {
        adjacency[from].push(to);
        adjacency[to].push(from);
    }

    let mut seen = vec![false; model.n];
    let mut components = 0;
    for root in 0..model.n {
        if seen[root] {
            continue;
        }
        components += 1;
        seen[root] = true;
        let mut pending = vec![root];
        while let Some(bus) = pending.pop() {
            for &neighbor in &adjacency[bus] {
                if !seen[neighbor] {
                    seen[neighbor] = true;
                    pending.push(neighbor);
                }
            }
        }
    }
    components
}

fn islanding_result(case: &powerio_prob::DcContingencyCase) -> DcContingencyResult {
    let instance = case.shared_instance().expect("islanding case was prepared");
    let model = DcModel::from_instance(&instance).expect("Tellegen must prepare the islanded model");
    assert!(connected_component_count(&model) > 1);
    let injection = committed_injection(&model, &model.gen_pg, &vec![0.0; model.n]).unwrap();
    assert!(
        dc_pf(&model, &injection).is_err(),
        "Tellegen DC solver must reject a disconnected case with a nonzero isolated injection"
    );
    let failure = DcContingencyFailure::new(
        DcContingencyFailureKind::Islanding,
        "the outage set disconnects the case from a single DC reference island",
    )
    .unwrap();
    DcContingencyResult::new(
        case.id().clone(),
        DcContingencyOutcome::Failed(failure),
    )
}

fn solve_case(case: &powerio_prob::DcContingencyCase) -> DcContingencyResult {
    let instance = case.shared_instance().expect("case was prepared");
    let model = DcModel::from_instance(&instance).unwrap();
    let injection = committed_injection(&model, &model.gen_pg, &vec![0.0; model.n]).unwrap();
    let solved = dc_pf(&model, &injection).unwrap();

    let network = instance.network();
    assert_eq!(model.bus_ids, (1..=network.buses().len()).collect::<Vec<_>>());
    assert_eq!(model.base_mva, 100.0);

    let mut bus_injection = vec![0.0; network.buses().len()];
    let mut branch_from = vec![0.0; network.branches().len()];
    let mut branch_to = vec![0.0; network.branches().len()];

    for (dense, &flow_pu) in solved.f.iter().enumerate() {
        let source_row = model.branch_source_rows[dense]
            .expect("case9 solver branches map to original PowerIO rows");
        let branch = &network.branches()[source_row];
        let flow_mw = flow_pu * model.base_mva;
        branch_from[source_row] = flow_mw;
        branch_to[source_row] = -flow_mw;

        let from = network
            .buses()
            .iter()
            .position(|bus| bus.id == branch.from)
            .expect("branch from bus exists");
        let to = network
            .buses()
            .iter()
            .position(|bus| bus.id == branch.to)
            .expect("branch to bus exists");
        bus_injection[from] += flow_mw;
        bus_injection[to] -= flow_mw;
    }

    let (expected_angles_deg, expected_flows_mw): (&[f64], &[f64]) =
        match case.id().to_string().as_str() {
            "case-001" => (
                &[0.0, 5.8793324347, -1.7884980755, -2.2111587230,
                  -13.8700209573, -4.6424008531, -4.3496054937, 0.0423248968,
                  -5.5193159219],
                &[67.0, f64::NAN, -90.0, 85.0, -5.0, -105.0, -163.0, 58.0, -67.0],
            ),
            "case-002" => (
                &[0.0, 21.1322455847, -6.6189475870, -2.2111587230,
                  -7.9349136793, -9.4728503633, -15.3287575507, 15.2952380468,
                  -0.3348904609],
                &[67.0, 105.0, 15.0, 85.0, 100.0, f64::NAN, -163.0, 163.0, 38.0],
            ),
            other => panic!("unexpected numerical reference case {other}"),
        };
    for (actual, expected) in solved.va.iter().map(|angle| angle.to_degrees()).zip(expected_angles_deg) {
        assert!((actual - expected).abs() < 1e-7, "angle mismatch for {}: {actual} vs {expected}", case.id());
    }
    for (row, expected) in expected_flows_mw.iter().enumerate() {
        if expected.is_finite() {
            assert!(
                (branch_from[row] - expected).abs() < 1e-7,
                "branch-flow mismatch for {} at row {row}: {} vs {expected}",
                case.id(),
                branch_from[row]
            );
        }
    }

    let solution = DcPfSolution::new(
        Arc::clone(&instance),
        Termination::Converged,
        solved.va.iter().map(|angle| angle.to_degrees()).collect(),
        bus_injection,
        branch_from,
        branch_to,
        vec![],
    )
    .unwrap();

    DcContingencyResult::new(
        case.id().clone(),
        DcContingencyOutcome::Solution(Box::new(solution)),
    )
}

#[test]
fn tellegen_consumes_powerio_dc_contingency_instances_and_reports() {
    let base = base_instance();
    let definitions = vec![
        DcContingencyDefinition::new(
            ContingencyId::new("case-001").unwrap(),
            vec![DcContingencyAction::OpenBranch {
                branch: branch_id(&base, 4, 5),
            }],
        )
        .with_label("duplicate source label"),
        DcContingencyDefinition::new(
            ContingencyId::new("case-002").unwrap(),
            vec![DcContingencyAction::OpenBranch {
                branch: branch_id(&base, 7, 8),
            }],
        )
        .with_label("duplicate source label"),
        DcContingencyDefinition::new(
            ContingencyId::new("case-island").unwrap(),
            vec![
                DcContingencyAction::OpenBranch {
                    branch: branch_id(&base, 1, 4),
                },
                DcContingencyAction::OpenBranch {
                    branch: branch_id(&base, 4, 5),
                },
                DcContingencyAction::OpenBranch {
                    branch: branch_id(&base, 4, 9),
                },
            ],
        )
        .with_label("radial island control"),
        DcContingencyDefinition::new(
            ContingencyId::new("case-unresolved").unwrap(),
            vec![DcContingencyAction::OpenBranch {
                branch: ComponentId::new("branch", "missing-equipment").unwrap(),
            }],
        ),
    ];

    let study = Arc::new(DcContingencyInstance::new(base.clone(), definitions).unwrap());
    assert_eq!(study.cases().len(), 4);
    assert_eq!(study.cases()[0].label(), study.cases()[1].label());
    assert_ne!(study.cases()[0].id(), study.cases()[1].id());

    for case in &study.cases()[..2] {
        let prepared = case.instance().unwrap();
        assert_eq!(
            prepared.branch_susceptance_formula(),
            base.branch_susceptance_formula()
        );
        assert_eq!(prepared.hvdc_treatment(), base.hvdc_treatment());
    }
    assert!(base.network().branches().iter().all(|branch| branch.in_service));

    let island = &study.cases()[2];
    assert!(island.is_prepared());
    let unresolved = &study.cases()[3];
    assert!(!unresolved.is_prepared());
    let preparation_failure = unresolved.preparation_failure().unwrap();
    assert_eq!(
        preparation_failure.kind(),
        DcContingencyFailureKind::UnknownEquipment
    );

    // Independent Tellegen solves produce typed PowerIO solutions against
    // each exact case-owned input. The island and unresolved outcomes remain
    // explicit, and delivery order is deliberately different from request order.
    let results = vec![
        DcContingencyResult::new(
            unresolved.id().clone(),
            DcContingencyOutcome::Failed(preparation_failure.clone()),
        ),
        islanding_result(island),
        solve_case(&study.cases()[1]),
        solve_case(&study.cases()[0]),
    ];
    let report = DcContingencyReport::new(Arc::clone(&study), results).unwrap();

    assert_eq!(report.results().len(), 4);
    for (position, case) in study.cases().iter().enumerate() {
        assert_eq!(report.results()[position].contingency_id(), case.id());
        assert_eq!(report.results()[position].request_position(), Some(position));
    }

    for result in &report.results()[..2] {
        let DcContingencyOutcome::Solution(solution) = result.outcome() else {
            panic!("Tellegen should return a typed solution for connected case");
        };
        assert_eq!(solution.termination(), &Termination::Converged);
        assert_eq!(
            solution.branch_order().len(),
            solution.instance().network().branches().len()
        );
    }
    let DcContingencyOutcome::Failed(island_failure) = report.results()[2].outcome() else {
        panic!("islanding case must remain an explicit failure");
    };
    assert_eq!(island_failure.kind(), DcContingencyFailureKind::Islanding);
    let DcContingencyOutcome::Failed(failure) = report.results()[3].outcome() else {
        panic!("unresolved case must remain an explicit failure");
    };
    assert_eq!(failure, preparation_failure);
}
