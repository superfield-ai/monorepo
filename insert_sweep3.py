import os
import re

def process_file(path):
    with open(path, 'r') as f:
        content = f.read()

    # We want to catch ANY `std::env::temp_dir().join(`
    if 'temp_dir().join(' not in content:
        return
        
    # And we ONLY care if it creates a directory that includes a pid or is a test helper that leaked.
    # The prompt explicitly mentions test helpers that create a std::env::temp_dir() scratch directory from a pid/nanos pattern.
    
    lines = content.split('\n')
    new_lines = []
    i = 0
    added_sweep = False
    while i < len(lines):
        line = lines[i]
        # Match `temp_dir().join(` and make sure we don't insert duplicate sweep calls
        if 'temp_dir().join(' in line and 'sweep_dead_scratch_dirs();' not in line:
            # Check if previous line is already a sweep call (which we added in step 1 or 2)
            if i > 0 and 'sweep_dead_scratch_dirs();' in lines[i-1]:
                new_lines.append(line)
            else:
                indent = len(line) - len(line.lstrip())
                new_lines.append(' ' * indent + 'sweep_dead_scratch_dirs();')
                new_lines.append(line)
                added_sweep = True
        else:
            new_lines.append(line)
        i += 1
        
    new_content = '\n'.join(new_lines)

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
    if added_sweep and 'fn sweep_dead_scratch_dirs()' not in content:
        new_content += '\n' + sweep_func

    with open(path, 'w') as f:
        f.write(new_content)
        if added_sweep:
            print(f"Updated {path}")

for root, _, files in os.walk('.'):
    for file in files:
        if file.endswith('.rs'):
            process_file(os.path.join(root, file))
