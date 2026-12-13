#![deny(unsafe_code)]

pub mod claude_code;
pub mod commands;
pub mod error;
pub mod export;
pub mod jobs;
pub mod model;
pub mod ollama;
pub mod storage;
pub mod transforms;
pub mod vault;

/// Version of the transform stdin/stdout JSON contract documented in CLAUDE.md.
pub const TRANSFORM_CONTRACT_VERSION: u32 = 1;

/// Where transform scripts live: `$OSINT_TRANSFORMS_DIR`, else the repo's `transforms/` in debug
/// builds, else the bundled `transforms/` resource directory.
fn transforms_dir(app: &tauri::App) -> std::path::PathBuf {
    use tauri::Manager;
    if let Some(dir) = std::env::var_os("OSINT_TRANSFORMS_DIR") {
        return dir.into();
    }
    if cfg!(debug_assertions) {
        return std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../transforms");
    }
    app.path().resource_dir().map(|d| d.join("transforms")).unwrap_or_else(|_| "transforms".into())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    use tauri::Manager;
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(jobs::Jobs::default())
        .manage(std::sync::Arc::new(claude_code::ClaudeRuns::default()))
        .setup(|app| {
            // The user's own transforms: <app data>/transforms/manifest.json (Settings ▸ Your transforms).
            let user_dir = app.path().app_data_dir().ok().map(|d| d.join("transforms"));
            let engine = transforms::TransformEngine::load(transforms_dir(app), user_dir, std::sync::Arc::new(vault::Keychain));
            app.manage(std::sync::Arc::new(engine));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::app_info,
            commands::case_open,
            commands::case_save,
            commands::transform_list,
            commands::transform_run,
            commands::transform_folders,
            commands::transform_reload,
            commands::transform_open_folder,
            commands::vault_status,
            commands::vault_set,
            commands::vault_delete,
            commands::export_case,
            commands::export_png,
            commands::network_check,
            commands::job_cancel,
            commands::ollama_models,
            commands::ollama_chat,
            commands::claude_code_status,
            commands::claude_code_run,
            commands::claude_code_send,
            commands::claude_code_close,
            commands::claude_code_tool_result
        ])
        .run(tauri::generate_context!())
        .expect("error while running libreOSINT");
}

#[cfg(test)]
mod tests {
    /// The About dialog shows the crate version; keep every place that states the version in step.
    #[test]
    fn versions_match() {
        let v = env!("CARGO_PKG_VERSION");
        let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap()["version"].as_str().unwrap().to_owned();
        assert_eq!(json(include_str!("../../package.json")), v, "package.json");
        assert_eq!(json(include_str!("../tauri.conf.json")), v, "tauri.conf.json");
        let bridge = include_str!("../../src/app/core/services/tauri-bridge.ts");
        assert!(bridge.contains(&format!("version: '{v}'")), "browser-preview version in tauri-bridge.ts");
    }

    const IPC_FIXTURES: &str = "../src/app/core/models/ipc-contract.fixtures.ts";

    /// Writes what each IPC type looks like on the wire as typed TypeScript constants. `ipc-contract.spec.ts`
    /// compiles them against the hand-written interfaces, so a field renamed, retyped, added or dropped on
    /// one side fails the Angular tests. This test fails while the file is stale; to refresh it run
    /// `UPDATE_IPC_FIXTURES=1 cargo test ipc_contract`.
    #[test]
    fn ipc_contract_fixtures_are_current() {
        use crate::model::{Edge, Entity, EntityType};
        use crate::storage::{CaseSnapshot, ChatMessage, Position};
        use crate::transforms::manifest::{Manifest, TransformSource};
        use crate::transforms::runner::{InputEntity, TransformResponse};
        use crate::transforms::{FolderInfo, KeyStatus};
        use serde_json::json;

        let at = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z").unwrap().with_timezone(&chrono::Utc);
        let (a, b) = (uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(2));
        let entity = |id, entity_type, value: &str| Entity {
            id,
            entity_type,
            value: value.into(),
            properties: json!({"source": "fixture"}).as_object().unwrap().clone(),
            notes: "note".into(),
            tags: vec!["tag".into()],
            created_at: at,
        };
        let case = CaseSnapshot {
            format: "libre-osint-case".into(),
            version: 1,
            name: "Fixture".into(),
            entities: vec![entity(a, EntityType::Domain, "example.com"), entity(b, EntityType::IPv4, "192.0.2.1")],
            edges: vec![Edge {
                id: uuid::Uuid::from_u128(3),
                source_id: a,
                target_id: b,
                label: "resolves_to".into(),
                transform_source: "domain_to_dns".into(),
                timestamp: at,
            }],
            positions: [(a, Position { x: 1.0, y: 2.5 })].into_iter().collect(),
            chat: vec![ChatMessage {
                id: "m1".into(),
                role: "user".into(),
                content: "hi".into(),
                meta: serde_json::Value::Null,
                created_at: at,
            }],
            skipped_entities: 2,
        };
        let manifest = r#"{"contract_version":1,"transforms":[{"id":"x","name":"X","description":"d","command":["python3","x.py"],"input_types":["Domain"],"output_types":["URL"],"timeout_s":5,"rate_limit":{"max_concurrent":1,"min_interval_ms":0},"requires_keys":["A_KEY"],"optional_keys":["B_KEY"]}]}"#;
        let mut entry = Manifest::parse(manifest).unwrap().transforms.remove(0);
        entry.source = TransformSource::User;
        let response: TransformResponse = serde_json::from_value(json!({
            "contract_version": 1,
            "entities": [{"ref": "e1", "type": "URL", "value": "https://example.com/", "properties": {"title": "t"}, "tags": []}],
            "edges": [{"source": "$input", "target": "e1", "label": "serves"}],
            "messages": [{"level": "info", "text": "ok"}],
            "data": {"results": 1},
        }))
        .unwrap();
        let input =
            InputEntity { id: a.to_string(), entity_type: EntityType::Domain, value: "example.com".into(), properties: Default::default() };
        let folders = FolderInfo {
            builtin_dir: "/app/transforms".into(),
            user_dir: Some("/data/transforms".into()),
            builtin_count: 11,
            user_count: 0,
            warnings: vec!["w".into()],
            error: None,
        };
        let key = KeyStatus { name: "B_KEY".into(), set: false, required: false, used_by: vec!["X".into()] };
        let status = crate::claude_code::Status {
            path: "/bin/claude".into(),
            version: "2.0".into(),
            logged_in: Some(true),
            auth_method: None,
            api_provider: None,
        };
        let run_end = crate::claude_code::RunEnd { exit_code: Some(0), results: 1 };

        let consts: [(&str, &str, serde_json::Value); 9] = [
            ("caseSnapshot", "CaseSnapshot", serde_json::to_value(&case).unwrap()),
            ("manifestEntry", "TransformManifestEntry", serde_json::to_value(&entry).unwrap()),
            ("transformResponse", "TransformResponse", serde_json::to_value(&response).unwrap()),
            ("transformInput", "TransformInput", serde_json::to_value(&input).unwrap()),
            ("transformFolders", "TransformFolders", serde_json::to_value(&folders).unwrap()),
            ("keyStatus", "KeyStatus", serde_json::to_value(&key).unwrap()),
            ("claudeCodeStatus", "ClaudeCodeStatus", serde_json::to_value(&status).unwrap()),
            ("claudeCodeRunEnd", "ClaudeCodeRunEnd", serde_json::to_value(&run_end).unwrap()),
            ("exportFormats", "ExportFormat[]", json!(["json", "graphml", "csv", "markdown"])),
        ];
        for f in ["json", "graphml", "csv", "markdown"] {
            serde_json::from_value::<crate::export::ExportFormat>(json!(f)).unwrap();
        }
        let mut out = String::from(
            "// Generated by `cargo test` (src-tauri/src/lib.rs, ipc_contract_fixtures_are_current). Do not edit:\n\
             // refresh with `UPDATE_IPC_FIXTURES=1 cargo test ipc_contract` after changing an IPC type.\n\
             import { CaseSnapshot } from './case';\n\
             import { TransformManifestEntry, TransformResponse } from './transform';\n\
             import { ClaudeCodeRunEnd, ClaudeCodeStatus, ExportFormat, KeyStatus, TransformFolders, TransformInput } from '../services/tauri-bridge';\n",
        );
        for (name, ty, value) in &consts {
            out.push_str(&format!("\nexport const {name}: {ty} = {};\n", serde_json::to_string_pretty(value).unwrap()));
        }
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(IPC_FIXTURES);
        if std::env::var_os("UPDATE_IPC_FIXTURES").is_some() {
            std::fs::write(&path, &out).unwrap();
        }
        let current = std::fs::read_to_string(&path).unwrap_or_default();
        assert!(current == out, "{IPC_FIXTURES} is stale: run `UPDATE_IPC_FIXTURES=1 cargo test ipc_contract`, then the Angular tests");
    }
}
