import os
import re

sweep_func = """
#[allow(dead_code)]
fn sweep_dead_scratch_dirs() {
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else { continue; };
        if !name_str.contains("forge") { continue; }
        let mut found_dead_pid = false;
        for part in name_str.split(|c: char| !c.is_ascii_digit()) {
            if part.is_empty() { continue; }
            if let Ok(pid) = part.parse::<u32>() {
                if pid > 1 && pid != std::process::id() {
                    if !std::path::Path::new(&format!("/proc/{pid}")).exists() {
                        found_dead_pid = true;
                        break;
                    }
                }
            }
        }
        if found_dead_pid {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}
"""

def process_file(path):
    with open(path, 'r') as f:
        content = f.read()

    if 'temp_dir().join(format!(' not in content:
        return
        
    if 'sweep_dead_scratch_dirs()' in content:
        # Already has sweep
        return

    # Check if we have process::id or as_nanos
    if 'std::process::id()' not in content and 'as_nanos()' not in content:
        return
        
    # Inject sweep calls before temp_dir().join(format!(
    lines = content.split('\n')
    new_lines = []
    i = 0
    while i < len(lines):
        line = lines[i]
        if 'temp_dir().join(format!(' in line and ('std::process::id()' in line or 'as_nanos()' in line or (i+1 < len(lines) and 'std::process::id()' in lines[i+1])):
            # find indentation
            indent = len(line) - len(line.lstrip())
            new_lines.append(' ' * indent + 'sweep_dead_scratch_dirs();')
            new_lines.append(line)
        else:
            new_lines.append(line)
        i += 1
        
    new_content = '\n'.join(new_lines)
    if 'sweep_dead_scratch_dirs' in new_content:
        new_content += '\n' + sweep_func

    with open(path, 'w') as f:
        f.write(new_content)
        print(f"Updated {path}")

for root, _, files in os.walk('.'):
    for file in files:
        if file.endswith('.rs'):
            process_file(os.path.join(root, file))
