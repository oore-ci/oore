//! Golden plans for repository pipeline files.
//!
//! Each `tests/fixtures/pipeline/<name>.yaml` is planned once per workflow
//! (or once, without workflows) and compared with `<name>[.<workflow>].plan.json`.
//! Run with `UPDATE_GOLDEN=1` to rewrite the expected files after an intended
//! change, then review the diff: for v1 files any change is a regression.

use oore_contract::{PlanRequest, parse_repository_config};

use super::golden::{check_golden, fixture_dir, fixtures};

#[test]
fn fixture_files_plan_to_their_golden_plans() {
    let yaml_files = fixtures("pipeline", "yaml");
    assert!(yaml_files.len() >= 4, "fixtures are missing");

    let mut checked = 0;
    for path in yaml_files {
        let raw = std::fs::read_to_string(&path).unwrap();
        let config = parse_repository_config(&raw)
            .unwrap_or_else(|error| panic!("{} is invalid:\n{error}", path.display()));
        let stem = path.file_stem().unwrap().to_str().unwrap().to_string();
        let workflows: Vec<Option<String>> = match config.workflow_names().as_slice() {
            [] => vec![None],
            names => names.iter().map(|name| Some(name.to_string())).collect(),
        };
        for workflow in workflows {
            let plan = config
                .plan(PlanRequest {
                    workflow: workflow.as_deref(),
                    ..PlanRequest::default()
                })
                .unwrap_or_else(|error| panic!("{stem} {workflow:?}: {error}"));
            let actual = serde_json::to_string_pretty(&plan).unwrap() + "\n";
            let golden = fixture_dir("pipeline").join(match &workflow {
                Some(workflow) => format!("{stem}.{workflow}.plan.json"),
                None => format!("{stem}.plan.json"),
            });
            check_golden(&golden, &actual);
            checked += 1;
        }
    }
    assert!(checked >= 7);
}
