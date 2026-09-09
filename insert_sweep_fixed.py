import os
import uuid

def process_file(path):
    with open(path, 'r') as f:
        content = f.read()

    if 'temp_dir().join(' not in content:
        return
        
    if 'sweep_dead_scratch_dirs_' in content:
        return

    uid = uuid.uuid4().hex[:8]
    func_name = f"sweep_dead_scratch_dirs_{uid}"
    
    new_content = content.replace('std::env::temp_dir().join(', f'{{ {func_name}(); std::env::temp_dir() }}.join(')
    if new_content == content:
        new_content = new_content.replace('env::temp_dir().join(', f'{{ {func_name}(); std::env::temp_dir() }}.join(')
    if new_content == content:
        new_content = new_content.replace('temp_dir().join(', f'{{ {func_name}(); std::env::temp_dir() }}.join(')
        
    sweep_func = f"""
#[allow(dead_code)]
fn {func_name}() {{
    let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) else {{
        return;
    }};
    for entry in entries.flatten() {{
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {{ continue; }};
        if !name_str.contains("forge") && !name_str.contains("workctl") && !name_str.contains("trunk") {{ continue; }}
        
        let mut belongs_to_us = false;
        let mut has_pid = false;
        let mut all_pids_dead = true;
        
        for part in name_str.split(|c: char| !c.is_ascii_digit()) {{
            if part.is_empty() {{ continue; }}
            if let Ok(pid) = part.parse::<u32>() {{
                has_pid = true;
                if pid == std::process::id() {{
                    belongs_to_us = true;
                }}
                #[cfg(unix)]
                if pid > 1 && std::path::Path::new(&format!("/proc/{{pid}}")).exists() {{
                    all_pids_dead = false;
                }}
            }}
        }}
        if has_pid && !belongs_to_us && all_pids_dead {{
            let _ = std::fs::remove_dir_all(entry.path());
        }}
    }}
}}
"""
    if new_content != content:
        new_content += '\n' + sweep_func
        with open(path, 'w') as f:
            f.write(new_content)
            print(f"Updated {path}")

for root, _, files in os.walk('/drive2/home/lucas/superfield/wt-test-fixtures-leak-tmp-dirs-workspace-wide'):
    if '/target/' in root or '/.git/' in root:
        continue
    for file in files:
        if file.endswith('.rs'):
            process_file(os.path.join(root, file))
