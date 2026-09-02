/// A finding from linting a workflow file.
#[derive(Debug, ::serde::Serialize)]
struct LintFinding {
    file: String,
    line: usize,
    reason: String,
    rewrite: Option<String>,
}

/// Result of linting a workflow file.
#[derive(Debug)]
struct LintResult {
    supported: Vec<LintFinding>,
    unsupported: Vec<LintFinding>,
    errors: Vec<LintFinding>,
}

/// Result of importing a workflow file.
#[derive(Debug)]
struct ImportResult {
    flow: Option<String>,
    errors: Vec<String>,
}

/// Lint a GitHub Actions workflow file for constructs forgectl will not run.
fn lint_workflow_file(file: &PathBuf) -> LintResult {
    let content = match std::fs::read_to_string(file) {
        Ok(c) => c,
        Err(e) => {
            return LintResult {
                supported: vec![],
                unsupported: vec![],
                errors: vec![LintFinding {
                    file: file.display().to_string(),
                    line: 0,
                    reason: format!("Failed to read file: {}", e),
                    rewrite: None,
                }],
            };
        }
    };

    let mut supported = Vec::new();
    let mut unsupported = Vec::new();
    let mut errors = Vec::new();

    // Parse as YAML
    let yaml: serde_yaml::Value = match serde_yaml::from_str(&content) {
        Ok(v) => v,
        Err(e) => {
            errors.push(LintFinding {
                file: file.display().to_string(),
                line: e.location().map(|l| l.line()).unwrap_or(0),
                reason: format!("YAML parse error: {}", e),
                rewrite: None,
            });
            return LintResult { supported, unsupported, errors };
        }
    };

    // Check for unsupported top-level keys
    if let Some(jobs) = yaml.get("jobs").and_then(|j| j.as_mapping()) {
        for (_job_name, job_value) in jobs {
            if let Some(job_map) = job_value.as_mapping() {
                // Check steps
                if let Some(steps) = job_map.get(serde_yaml::Value::String("steps".to_string())).and_then(|s| s.as_sequence()) {
                    for (idx, step) in steps.iter().enumerate() {
                        if let Some(step_map) = step.as_mapping() {
                            // Check uses (actions)
                            let uses = step_map.get(serde_yaml::Value::String("uses".to_string()))
                                .and_then(|u| u.as_str());
                            if let Some(uses) = uses {
                                let line = step_map.get(serde_yaml::Value::String("uses".to_string()))
                                    .and_then(|v| serde_yaml::from_value::<serde_yaml::Value>(v.clone()).ok())
                                    .and_then(|val| {
                                        let s = val.as_str();
                                        s.map(|_| ())
                                    })
                                    .map(|_| find_line(&content, uses))
                                    .unwrap_or(idx + 1);

                                match action_shim(uses) {
                                    Ok(rewrite) => {
                                        supported.push(LintFinding {
                                            file: file.display().to_string(),
                                            line,
                                            reason: format!("uses: {}", uses),
                                            rewrite: Some(rewrite.join("; ")),
                                        });
                                    }
                                    Err(reason) => {
                                        unsupported.push(LintFinding {
                                            file: file.display().to_string(),
                                            line,
                                            reason: format!("uses: {} — {}", uses, reason),
                                            rewrite: None,
                                        });
                                    }
                                }
                            }

                            // Check if condition
                            if let Some(if_cond) = step_map.get(serde_yaml::Value::String("if".to_string())).and_then(|i| i.as_str()) {
                                if !if_cond.is_empty() {
                                    unsupported.push(LintFinding {
                                        file: file.display().to_string(),
                                        line: idx + 1,
                                        reason: format!("if: '{}' — condition expressions not supported", if_cond),
                                        rewrite: None,
                                    });
                                }
                            }

                            // Check strategy matrix
                            if let Some(_strategy) = step_map.get(serde_yaml::Value::String("strategy".to_string())) {
                                unsupported.push(LintFinding {
                                    file: file.display().to_string(),
                                    line: idx + 1,
                                    reason: "strategy: matrix and other strategy options not supported".to_string(),
                                    rewrite: None,
                                });
                            }

                            // Check timeout-minutes
                            if let Some(timeout) = step_map.get(serde_yaml::Value::String("timeout-minutes".to_string())) {
                                let timeout_str = match timeout {
                                    serde_yaml::Value::String(s) => s.clone(),
                                    _ => format!("{:?}", timeout),
                                };
                                unsupported.push(LintFinding {
                                    file: file.display().to_string(),
                                    line: idx + 1,
                                    reason: format!("timeout-minutes: {} — not supported", timeout_str),
                                    rewrite: None,
                                });
                            }

                            // Check services
                            if let Some(_services) = step_map.get(serde_yaml::Value::String("services".to_string())) {
                                unsupported.push(LintFinding {
                                    file: file.display().to_string(),
                                    line: idx + 1,
                                    reason: "services: container services not supported".to_string(),
                                    rewrite: None,
                                });
                            }
                        }
                    }
                }

                // Check runs-on at job level
                if let Some(runs_on) = job_map.get(serde_yaml::Value::String("runs-on".to_string())) {
                    if let Some(runs_on_str) = runs_on.as_str() {
                        if runs_on_str != "ubuntu-latest" && !runs_on_str.starts_with("self-hosted") {
                            unsupported.push(LintFinding {
                                file: file.display().to_string(),
                                line: 1,
                                reason: format!("runs-on: '{}' — only ubuntu-latest and self-hosted supported", runs_on_str),
                                rewrite: None,
                            });
                        }
                    } else if let Some(_arr) = runs_on.as_sequence() {
                        unsupported.push(LintFinding {
                            file: file.display().to_string(),
                            line: 1,
                            reason: "runs-on: array not supported — use single label".to_string(),
                            rewrite: None,
                        });
                    }
                }

                // Check needs at job level
                if let Some(_needs) = job_map.get(serde_yaml::Value::String("needs".to_string())) {
                    unsupported.push(LintFinding {
                        file: file.display().to_string(),
                        line: 1,
                        reason: "needs: job dependencies not supported — use step-level needs: in forgectl flows".to_string(),
                        rewrite: None,
                    });
                }
            }
        }
    }

    // Check triggers (on:)
    if let Some(triggers) = yaml.get("on") {
        check_triggers(triggers, &mut unsupported, file.display().to_string());
    }

    // Check for env at top level
    if let Some(_env) = yaml.get("env") {
        unsupported.push(LintFinding {
            file: file.display().to_string(),
            line: 1,
            reason: "env: top-level environment variables not supported".to_string(),
            rewrite: None,
        });
    }

    // Check for permissions
    if let Some(_perms) = yaml.get("permissions") {
        unsupported.push(LintFinding {
            file: file.display().to_string(),
            line: 1,
            reason: "permissions: not supported".to_string(),
            rewrite: None,
        });
    }

    LintResult { supported, unsupported, errors }
}

/// Import a GitHub Actions workflow file as a forgectl flow.
fn import_workflow_file(file: &PathBuf) -> ImportResult {
    let content = match std::fs::read_to_string(file) {
        Ok(c) => c,
        Err(e) => {
            return ImportResult {
                flow: None,
                errors: vec![format!("Failed to read file: {}", e)],
            };
        }
    };

    // First lint to see if importable
    let lint_result = lint_workflow_file(file);
    if !lint_result.unsupported.is_empty() || !lint_result.errors.is_empty() {
        let mut errors = Vec::new();
        for finding in lint_result.unsupported {
            errors.push(finding.reason);
        }
        for finding in lint_result.errors {
            errors.push(finding.reason);
        }
        return ImportResult { flow: None, errors };
    }

    // Parse as FlowYaml using the existing parser
    let flow_yaml: forge_flow::parse::FlowYaml = match serde_saphyr::from_str(&content) {
        Ok(v) => v,
        Err(e) => {
            return ImportResult {
                flow: None,
                errors: vec![format!("YAML parse error: {}", e)],
            };
        }
    };

    // Convert to Flow
    let flow: forge_flow::types::Flow = match flow_yaml.try_into() {
        Ok(f) => f,
        Err(e) => {
            return ImportResult {
                flow: None,
                errors: vec![format!("Flow conversion error: {}", e)],
            };
        }
    };

    // Serialize to YAML
    let flow_yaml_output = match serde_yaml::to_string(&flow) {
        Ok(y) => y,
        Err(e) => {
            return ImportResult {
                flow: None,
                errors: vec![format!("YAML serialization error: {}", e)],
            };
        }
    };

    ImportResult {
        flow: Some(flow_yaml_output),
        errors: vec![],
    }
}

/// Check triggers for unsupported events
fn check_triggers(triggers: &serde_yaml::Value, unsupported: &mut Vec<LintFinding>, file: String) {
    if let Some(map) = triggers.as_mapping() {
        for (key, value) in map {
            let key_str = key.as_str().unwrap_or("");
            match key_str {
                "push" | "pull_request" | "workflow_dispatch" | "schedule" | "release" => {
                    // Supported triggers
                }
                _ => {
                    unsupported.push(LintFinding {
                        file: file.clone(),
                        line: 1,
                        reason: format!("on.{}: trigger not supported", key_str),
                        rewrite: None,
                    });
                }
            }
            // Check nested config for push/pull_request
            if key_str == "push" || key_str == "pull_request" {
                if let Some(v) = value.as_mapping() {
                    if v.contains_key(serde_yaml::Value::String("branches".to_string())) {
                        // branches filter not supported in triggers
                        unsupported.push(LintFinding {
                            file: file.clone(),
                            line: 1,
                            reason: format!("on.{}.branches: branch filters not supported", key_str),
                            rewrite: None,
                        });
                    }
                    if v.contains_key(serde_yaml::Value::String("paths".to_string())) {
                        unsupported.push(LintFinding {
                            file: file.clone(),
                            line: 1,
                            reason: format!("on.{}.paths: path filters not supported", key_str),
                            rewrite: None,
                        });
                    }
                    if v.contains_key(serde_yaml::Value::String("tags".to_string())) {
                        unsupported.push(LintFinding {
                            file: file.clone(),
                            line: 1,
                            reason: format!("on.{}.tags: tag filters not supported", key_str),
                            rewrite: None,
                        });
                    }
                }
            }
        }
    } else if let Some(seq) = triggers.as_sequence() {
        for item in seq {
            if let Some(s) = item.as_str() {
                match s {
                    "push" | "pull_request" | "workflow_dispatch" | "schedule" | "release" => {}
                    _ => {
                        unsupported.push(LintFinding {
                            file: file.clone(),
                            line: 1,
                            reason: format!("on.{}: trigger not supported", s),
                            rewrite: None,
                        });
                    }
                }
            }
        }
    }
}

/// Find line number of a string in content (approximate)
fn find_line(content: &str, needle: &str) -> usize {
    for (idx, line) in content.lines().enumerate() {
        if line.contains(needle) {
            return idx + 1;
        }
    }
    1
}
