use std::collections::HashMap;
use std::path::Path;

use crate::parse::parse_flow_yaml_named;
use crate::types::Flow;

/// Discovers all flow YAML files in standard directories under a repository root.
pub fn discover_flows(repo_root: &Path) -> HashMap<String, Flow> {
    let mut flows = HashMap::new();
    let dirs = [".github/workflows", ".forgectl/flows", "flows"];

    for dir in dirs {
        let full_dir = repo_root.join(dir);
        if let Ok(entries) = std::fs::read_dir(full_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_file() {
                    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                    if ext == "yaml" || ext == "yml" {
                        let id = path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or("")
                            .to_string();
                        if id.is_empty() {
                            continue;
                        }

                        if let Ok(text) = std::fs::read_to_string(&path) {
                            if let Ok(flow) =
                                parse_flow_yaml_named(&text, &path.display().to_string())
                            {
                                flows.insert(id, flow);
                            }
                        }
                    }
                }
            }
        }
    }

    flows
}
