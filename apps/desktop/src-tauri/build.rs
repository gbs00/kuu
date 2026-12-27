use std::fs;
use std::path::Path;

const WORKER_REL_PATH: &str = "resources/defuddle-worker.cjs";
const WORKER_STUB_MARKER: &str = "KUU_DEFUDDLE_WORKER_UNBUILT_STUB";

fn main() {
    println!("cargo:rerun-if-changed={WORKER_REL_PATH}");

    let worker_path = Path::new(WORKER_REL_PATH);
    let is_release_bundle = std::env::var_os("CARGO_FEATURE_CUSTOM_PROTOCOL").is_some();

    if !worker_path.exists() {
        if is_release_bundle {
            panic!(
                "Missing bundled Defuddle worker at `{WORKER_REL_PATH}`. Run `npm -w @kuu/extractor run build` before building release."
            );
        }
        if let Some(parent) = worker_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let stub = format!(
            "// {WORKER_STUB_MARKER}\nprocess.stderr.write('Kuu Defuddle worker bundle not built yet\\n');\nprocess.exit(1);\n"
        );
        fs::write(worker_path, stub)
            .expect("Failed creating unbuilt Defuddle worker stub for dev/test build");
    } else if is_release_bundle {
        if let Ok(head) = fs::read_to_string(worker_path) {
            if head.contains(WORKER_STUB_MARKER) {
                panic!(
                    "`{WORKER_REL_PATH}` is still an unbuilt stub. Run `npm -w @kuu/extractor run build` before building release."
                );
            }
        }
    }

    tauri_build::build()
}
