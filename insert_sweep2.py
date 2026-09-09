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
        
    # Check if process::id or as_nanos is anywhere in the file
    if 'std::process::id()' not in content and 'as_nanos()' not in content:
        return

    # Check if sweep is already inserted
    if 'sweep_dead_scratch_dirs();' in content:
        # maybe we need to find remaining missing calls, but let's just do a robust regex
        pass

    # We will just replace EVERY `temp_dir().join(format!(` with `sweep_dead_scratch_dirs(); temp_dir().join(format!(`
    # but we need to insert it correctly taking indentation into account.
    
    lines = content.split('\n')
    new_lines = []
    i = 0
    added_sweep = False
    while i < len(lines):
        line = lines[i]
        if 'temp_dir().join(format!(' in line and 'sweep_dead_scratch_dirs();' not in line:
            indent = len(line) - len(line.lstrip())
            new_lines.append(' ' * indent + 'sweep_dead_scratch_dirs();')
            new_lines.append(line)
            added_sweep = True
        else:
            new_lines.append(line)
        i += 1
        
    new_content = '\n'.join(new_lines)
    
    if added_sweep and 'sweep_dead_scratch_dirs' not in content:
        new_content += '\n' + sweep_func

    with open(path, 'w') as f:
        f.write(new_content)
        print(f"Updated {path}")

for root, _, files in os.walk('.'):
    for file in files:
        if file.endswith('.rs'):
            process_file(os.path.join(root, file))
