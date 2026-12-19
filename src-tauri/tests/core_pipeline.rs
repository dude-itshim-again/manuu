use aes_gcm::aead::{Aead, KeyInit, OsRng};
use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::{Aes256Gcm, Nonce};
use chrono::Utc;
use manuu_lib::backup;
use manuu_lib::capture::is_blocked_by_privacy_rules;
use manuu_lib::db::{self, MemorySearchHit, SearchScope};
use manuu_lib::embeddings::TextEmbedderCache;
use manuu_lib::bookmarks::{
    match_bookmarks_in_memory, parse_chromium_bookmarks_json, BookmarkCache,
};
use manuu_lib::landrop::{sanitize_upload_filename, verify_session_token};
use manuu_lib::plugins::{self, PluginManifest};
use manuu_lib::workspaces::SavedWindow;
use manuu_lib::rag::{build_cited_context, validate_localhost_url};
use manuu_lib::router::{
    find_alias_by_trigger, is_workflow_step_guarded, normalize_query, parse_ask_query,
    parse_system_command, parse_tier2_intent, resolve_tier2_hit, WorkflowStep,
};
use manuu_lib::snippets::expand_snippet_placeholders;
use manuu_lib::sysctrl::is_guarded_sys_action;
use manuu_lib::utils_cmd::evaluate_inline_utility;
use std::path::PathBuf;

fn temp_test_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "manuu_integ_{tag}_{}_{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or(0)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp integration dir");
    dir
}

#[test]
fn router_waterfall_and_guardrail_classification() {
    let dir = temp_test_dir("router");
    let db_path = dir.join("memory.db");
    let conn = db::init_db(&db_path).expect("init_db");

    // Tier 0: inline math & unit conversions resolve immediately without DB
    let math = evaluate_inline_utility("(2500 * 1.18) / 2").expect("tier 0 math");
    assert_eq!(math.answer, "1475");
    let conv = evaluate_inline_utility("120 km to miles").expect("tier 0 conversion");
    assert!(conv.answer.contains("mi"));

    // Tier 1: exact alias ("open whatsapp" -> whatsapp alias)
    assert!(evaluate_inline_utility("open whatsapp").is_none());
    let clean = normalize_query("open whatsapp");
    assert_eq!(clean, "whatsapp");
    let alias = find_alias_by_trigger(&conn, &clean)
        .expect("alias query")
        .expect("whatsapp alias seeded");
    assert_eq!(alias.launch_type, "web_app");
    assert_eq!(alias.target, "https://web.whatsapp.com");

    // Seed captures for Tier 2 & Tier 3
    db::insert_capture(
        &conn,
        &Utc::now().to_rfc3339(),
        "msedge.exe",
        "Architecture Diagram PDF",
        Some("D:\\docs\\architecture_diagram.pdf"),
        "arch.webp",
        "1111222233334444",
        "system architecture diagram microservices",
    )
    .expect("insert arch capture");

    // Tier 2: Action + Memory resolution
    let intent = parse_tier2_intent("open the architecture diagram from today")
        .expect("tier 2 intent parsed");
    assert_eq!(intent.clean_query, "architecture diagram");
    assert!(intent.since_iso.is_some());

    let empty_cache = TextEmbedderCache::new(dir.join("missing.onnx"), dir.join("missing.json"));
    let tier2 = resolve_tier2_hit(&conn, &empty_cache, &intent)
        .expect("resolve_tier2_hit")
        .expect("tier 2 hit");
    assert!(tier2.is_source_path);
    assert_eq!(tier2.open_target, "D:\\docs\\architecture_diagram.pdf");

    // Tier 3: Unified memory fallback
    let hits = db::search_unified_hybrid(
        &conn,
        "microservices",
        None,
        5,
        SearchScope::Unified,
        None,
        None,
        false,
    )
    .expect("tier 3 search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].window_title, "Architecture Diagram PDF");

    // Guarded commands: sleep / restart / shutdown / kill / shell
    let (sleep_act, _, _) = parse_system_command("sleep").expect("sleep sys cmd");
    assert!(is_guarded_sys_action(&sleep_act));
    let (vol_act, _, _) = parse_system_command("vol 40").expect("vol sys cmd");
    assert!(!is_guarded_sys_action(&vol_act));

    let kill_step = WorkflowStep {
        step_type: "kill".to_string(),
        target: Some("notepad.exe".to_string()),
        hint: None,
        action: None,
        value: None,
    };
    let shell_step = WorkflowStep {
        step_type: "shell".to_string(),
        target: Some("echo hi".to_string()),
        hint: None,
        action: None,
        value: None,
    };
    let safe_step = WorkflowStep {
        step_type: "sys".to_string(),
        target: None,
        hint: None,
        action: Some("mute".to_string()),
        value: None,
    };
    assert!(is_workflow_step_guarded(&kill_step));
    assert!(is_workflow_step_guarded(&shell_step));
    assert!(!is_workflow_step_guarded(&safe_step));

    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn privacy_rules_block_sensitive_processes_and_titles() {
    let dir = temp_test_dir("privacy");
    let db_path = dir.join("memory.db");
    let conn = db::init_db(&db_path).expect("init_db");

    assert!(is_blocked_by_privacy_rules(&conn, "1password.exe", "Vault"));
    assert!(is_blocked_by_privacy_rules(&conn, "bitwarden.exe", "Bitwarden"));
    assert!(is_blocked_by_privacy_rules(&conn, "keepass.exe", "Database.kdbx"));
    assert!(is_blocked_by_privacy_rules(
        &conn,
        "msedge.exe",
        "Bank Portal - [InPrivate] - Microsoft Edge"
    ));
    assert!(is_blocked_by_privacy_rules(
        &conn,
        "brave.exe",
        "Account Sign in - Brave"
    ));
    assert!(is_blocked_by_privacy_rules(
        &conn,
        "chrome.exe",
        "Change Password - Incognito"
    ));
    assert!(!is_blocked_by_privacy_rules(
        &conn,
        "notepad.exe",
        "meeting_notes.txt - Notepad"
    ));

    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn aes_gcm_crypto_roundtrip_and_tamper_rejection() {
    let mut key = [0u8; 32];
    let mut nonce_bytes = [0u8; 12];
    OsRng.fill_bytes(&mut key);
    OsRng.fill_bytes(&mut nonce_bytes);

    let cipher = Aes256Gcm::new_from_slice(&key).expect("cipher");
    let nonce = Nonce::from_slice(&nonce_bytes);
    let plaintext = b"manuu local-first multimodal memory payload 12345";

    let mut ciphertext = cipher.encrypt(nonce, plaintext.as_ref()).expect("encrypt");
    let decrypted = cipher.decrypt(nonce, ciphertext.as_ref()).expect("decrypt");
    assert_eq!(decrypted, plaintext);

    // Flip 1 bit in ciphertext and verify AEAD tag verification rejects it
    ciphertext[0] ^= 0x01;
    assert!(cipher.decrypt(nonce, ciphertext.as_ref()).is_err());
}

#[test]
fn rrf_fusion_ranks_dual_source_hits_above_single_source() {
    let dir = temp_test_dir("rrf");
    let db_path = dir.join("memory.db");
    let conn = db::init_db(&db_path).expect("init_db");

    // Capture A: matches FTS5 ("budget") AND vector v_query -> hybrid
    let id_hybrid = db::insert_capture(
        &conn,
        "2026-12-19T10:00:00Z",
        "code.exe",
        "Quarterly Budget Sheet",
        None,
        "a.webp",
        "aaaa",
        "annual engineering budget review",
    )
    .expect("insert hybrid");

    // Capture B: matches FTS5 ("budget") only -> text
    let id_text_only = db::insert_capture(
        &conn,
        "2026-12-19T10:01:00Z",
        "notepad.exe",
        "Notes",
        None,
        "b.webp",
        "bbbb",
        "budget draft notes",
    )
    .expect("insert text only");

    // Capture C: matches vector v_query only -> visual
    let id_vec_only = db::insert_capture(
        &conn,
        "2026-12-19T10:02:00Z",
        "msedge.exe",
        "Spreadsheet Chart",
        None,
        "c.webp",
        "cccc",
        "unrelated chart labels",
    )
    .expect("insert vec only");

    let mut v_query = vec![0.0f32; 512];
    v_query[0] = 1.0;

    let mut v_unrelated = vec![0.0f32; 512];
    v_unrelated[10] = 1.0;

    db::save_capture_embedding(&conn, id_hybrid, "mobileclip2-s0", &v_query).expect("emb A");
    db::save_capture_embedding(&conn, id_text_only, "mobileclip2-s0", &v_unrelated)
        .expect("emb B");
    db::save_capture_embedding(&conn, id_vec_only, "mobileclip2-s0", &v_query).expect("emb C");

    let hits = db::search_unified_hybrid(
        &conn,
        "budget",
        Some(&v_query),
        5,
        SearchScope::ScreenOnly,
        None,
        None,
        false,
    )
    .expect("hybrid rrf");

    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0].id, id_hybrid);
    assert_eq!(hits[0].match_source, "hybrid");
    assert!(hits[0].score > hits[1].score);
    assert!(hits[0].score > hits[2].score);

    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn config_backup_export_clear_and_reimport_preserves_parity() {
    let dir = temp_test_dir("config_parity");
    let db_path = dir.join("memory.db");
    let conn = db::init_db(&db_path).expect("init_db");

    db::upsert_app_alias_full(&conn, "docs", "url", "https://docs.rs", "Docs.rs", 5)
        .expect("add custom alias");
    db::upsert_privacy_rule(&conn, "process", "keepassxc.exe").expect("add privacy rule");
    db::upsert_workflow_by_trigger(
        &conn,
        "standup",
        "Open standup tools",
        r#"[{"type":"sys","action":"mute"}]"#,
        2,
    )
    .expect("add workflow");

    let before_aliases = db::list_app_aliases(&conn).expect("before aliases");
    let before_workflows = db::list_workflows(&conn).expect("before workflows");
    let before_rules = db::load_privacy_rules(&conn).expect("before rules");

    let export_path = dir.join("portable_config.json");
    backup::export_config_json(&conn, &export_path).expect("export config");

    // Clear all config tables
    conn.execute_batch(
        "DELETE FROM app_aliases;
         DELETE FROM workflows;
         DELETE FROM privacy_rules;",
    )
    .expect("clear config tables");

    assert!(db::list_app_aliases(&conn).expect("empty aliases").is_empty());
    assert!(db::list_workflows(&conn).expect("empty workflows").is_empty());
    assert!(db::load_privacy_rules(&conn).expect("empty rules").is_empty());

    backup::import_config_json(&conn, &export_path).expect("re-import config");

    let after_aliases = db::list_app_aliases(&conn).expect("after aliases");
    let after_workflows = db::list_workflows(&conn).expect("after workflows");
    let after_rules = db::load_privacy_rules(&conn).expect("after rules");

    assert_eq!(after_aliases.len(), before_aliases.len());
    assert_eq!(after_workflows.len(), before_workflows.len());
    assert_eq!(after_rules.len(), before_rules.len());
    assert!(after_aliases.iter().any(|a| a.trigger == "docs" && a.use_count == 5));
    assert!(after_workflows.iter().any(|w| w.trigger == "standup" && w.use_count == 2));
    assert!(after_rules.iter().any(|r| r.pattern == "keepassxc.exe"));

    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn localhost_url_guardrail_blocks_external_hosts_and_schemes() {
    assert!(validate_localhost_url("http://127.0.0.1:11434/v1").is_ok());
    assert!(validate_localhost_url("http://localhost:8080/v1").is_ok());
    assert!(validate_localhost_url("http://[::1]:11434/v1").is_ok());

    assert!(validate_localhost_url("https://api.openai.com/v1").is_err());
    assert!(validate_localhost_url("http://192.168.1.5:11434/v1").is_err());
    assert!(validate_localhost_url("http://evil.localhost.com/v1").is_err());
    assert!(validate_localhost_url("http://127.0.0.1@evil.com/v1").is_err());
    assert!(validate_localhost_url("https://127.0.0.1:11434/v1").is_err());
}

#[test]
fn rag_context_builder_respects_budget_and_preserves_indices() {
    let huge_text = "architecture ".repeat(400);
    let hits: Vec<MemorySearchHit> = (1..=8)
        .map(|i| MemorySearchHit {
            id: i,
            result_kind: if i % 2 == 0 { "file" } else { "screen" }.to_string(),
            captured_at: "2026-12-19T12:00:00Z".to_string(),
            app_name: if i % 2 == 0 { "PDF" } else { "code.exe" }.to_string(),
            window_title: format!("Doc {i}"),
            source_path: Some(format!("D:\\docs\\doc_{i}.pdf")),
            image_path: if i % 2 == 0 {
                String::new()
            } else {
                format!("cap_{i}.webp")
            },
            file_path: if i % 2 == 0 {
                Some(format!("D:\\docs\\doc_{i}.pdf"))
            } else {
                None
            },
            file_type: if i % 2 == 0 { Some("pdf".to_string()) } else { None },
            page_number: if i % 2 == 0 { Some(i) } else { None },
            ocr_text: huge_text.clone(),
            snippet: "architecture snippet".to_string(),
            match_source: "hybrid".to_string(),
            score: 0.05,
        })
        .collect();

    let max_budget = 1200;
    let (sources, context) = build_cited_context(&hits, max_budget);

    assert!(!sources.is_empty());
    assert!(context.len() <= max_budget);
    for (pos, src) in sources.iter().enumerate() {
        let expected_idx = pos + 1;
        assert_eq!(src.index, expected_idx);
        assert!(context.contains(&format!("[{expected_idx}]")));
    }

    assert_eq!(
        parse_ask_query("? why did build fail"),
        Some("why did build fail".to_string())
    );
    assert_eq!(
        parse_ask_query("ask: summarize notes"),
        Some("summarize notes".to_string())
    );
    assert_eq!(parse_ask_query("open whatsapp"), None);
}

#[test]
fn snippet_placeholder_expansion_and_fts_search() {
    let dir = temp_test_dir("snippets");
    let db_path = dir.join("memory.db");
    let conn = db::init_db(&db_path).expect("init_db");

    let saved = db::upsert_snippet(
        &conn,
        None,
        "!standup",
        "Daily Standup",
        "Date: {{date}} | Clip: {{clipboard}} | ID: {{uuid}}",
        "work daily",
    )
    .expect("upsert snippet");
    assert_eq!(saved.trigger, "standup");

    let expanded = expand_snippet_placeholders(&saved.body, Some("PR #42 merged"));
    assert!(expanded.contains("Date: 20"));
    assert!(expanded.contains("Clip: PR #42 merged"));
    assert!(!expanded.contains("{{date}}"));
    assert!(!expanded.contains("{{clipboard}}"));
    assert!(!expanded.contains("{{uuid}}"));

    let fts_hits = db::search_unified_hybrid(
        &conn,
        "Standup",
        None,
        5,
        SearchScope::SnippetOnly,
        None,
        None,
        false,
    )
    .expect("search_snippets_fts");
    assert_eq!(fts_hits.len(), 1);
    assert_eq!(fts_hits[0].result_kind, "snippet");
    assert_eq!(fts_hits[0].source_path.as_deref(), Some("standup"));

    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn plugin_manifest_validation_and_default_untrusted_gate() {
    let dir = temp_test_dir("plugins");
    let plugins_root = dir.join("plugins");
    let db_path = dir.join("memory.db");
    let conn = db::init_db(&db_path).expect("init_db");

    // 1. Starter plugin seeds cleanly and defaults to untrusted (`trusted == false`)
    let discovered = plugins::discover_plugins(&conn, &plugins_root);
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].id, "ip-info");
    assert!(!discovered[0].trusted);

    // 2. Reject missing required fields
    let plugin_dir = plugins_root.join("ip-info");
    let missing_cmd = PluginManifest {
        id: "bad".to_string(),
        name: "Bad".to_string(),
        trigger: "bad".to_string(),
        command: "  ".to_string(),
        args: vec![],
        timeout_ms: None,
        output_mode: None,
    };
    assert!(plugins::validate_manifest(&missing_cmd, &plugin_dir).is_err());

    // 3. Reject path traversal or absolute script paths outside plugin folder
    let traversal = PluginManifest {
        id: "escape".to_string(),
        name: "Escape".to_string(),
        trigger: "esc".to_string(),
        command: "powershell".to_string(),
        args: vec!["-File".to_string(), "../../secret.ps1".to_string()],
        timeout_ms: None,
        output_mode: None,
    };
    assert!(plugins::validate_manifest(&traversal, &plugin_dir).is_err());

    let abs_path = PluginManifest {
        id: "abs".to_string(),
        name: "Abs".to_string(),
        trigger: "abs".to_string(),
        command: "powershell".to_string(),
        args: vec!["-File".to_string(), "C:\\Windows\\Temp\\evil.ps1".to_string()],
        timeout_ms: None,
        output_mode: None,
    };
    assert!(plugins::validate_manifest(&abs_path, &plugin_dir).is_err());

    // 4. Trust toggle persists cleanly
    db::set_plugin_trust(&conn, "ip-info", true).expect("trust ip-info");
    let after = plugins::discover_plugins(&conn, &plugins_root);
    assert!(after[0].trusted);

    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn landrop_token_verification_and_filename_sanitization() {
    let token = "a1b2c3d4e5f6a1b2c3d4e5f6a1b2c3d4";
    assert!(verify_session_token(&format!("/s/{token}"), token));
    assert!(verify_session_token(&format!("/s/{token}/upload"), token));
    assert!(verify_session_token(&format!("/s/{token}/text?x=1"), token));
    assert!(!verify_session_token("/s/wrongtoken", token));
    assert!(!verify_session_token(&format!("/s/{token}extra"), token));
    assert!(!verify_session_token("/upload", token));

    assert_eq!(sanitize_upload_filename("../../etc/passwd"), "passwd");
    assert_eq!(sanitize_upload_filename("..\\..\\evil:file?.txt"), "evilfile.txt");
    let blank = sanitize_upload_filename("   ");
    assert!(blank.starts_with("drop_") && blank.ends_with(".bin"));
    assert_eq!(sanitize_upload_filename("CON.txt"), "drop_CON.txt");
    assert_eq!(sanitize_upload_filename("photo_2026.jpg"), "photo_2026.jpg");
}

#[test]
fn chromium_bookmarks_recursive_parser_and_db_fts() {
    let dir = temp_test_dir("bookmarks");
    let sample = r#"{
      "version": 1,
      "roots": {
        "bookmark_bar": {
          "type": "folder",
          "name": "Bookmarks bar",
          "children": [
            {
              "type": "url",
              "name": "Rust Docs",
              "url": "https://doc.rust-lang.org/book/"
            },
            {
              "type": "folder",
              "name": "Work",
              "children": [
                {
                  "type": "url",
                  "name": "Architecture RFC",
                  "url": "https://example.com/rfc"
                }
              ]
            }
          ]
        },
        "other": {
          "type": "folder",
          "name": "Other",
          "children": [
            {
              "type": "url",
              "name": "Local Grafana",
              "url": "http://127.0.0.1:3000/"
            }
          ]
        }
      }
    }"#;

    let parsed = parse_chromium_bookmarks_json("Brave", sample);
    assert_eq!(parsed.len(), 3);
    assert!(parsed
        .iter()
        .any(|b| b.title == "Architecture RFC" && b.folder_path.contains("Work")));

    let cache = BookmarkCache(std::sync::RwLock::new(parsed.clone()));
    let mem_hits = match_bookmarks_in_memory(&cache, "grafana", 5);
    assert_eq!(mem_hits.len(), 1);
    assert_eq!(mem_hits[0].url, "http://127.0.0.1:3000/");

    let db_path = dir.join("memory.db");
    let conn = db::init_db(&db_path).expect("init_db");
    db::replace_bookmarks(&conn, &parsed).expect("replace_bookmarks");
    let fts_hits = db::search_bookmarks_fts(&conn, "Architecture", 5).expect("search_bookmarks_fts");
    assert_eq!(fts_hits.len(), 1);
    assert_eq!(fts_hits[0].source_path.as_deref(), Some("https://example.com/rfc"));

    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn workspace_json_and_sqlite_round_trip() {
    let dir = temp_test_dir("workspaces");
    let db_path = dir.join("memory.db");
    let conn = db::init_db(&db_path).expect("init_db");

    let layout = vec![
        SavedWindow {
            exe_path: "C:\\Windows\\System32\\notepad.exe".to_string(),
            exe_name: "notepad.exe".to_string(),
            title: "notes.txt - Notepad".to_string(),
            app_url: None,
            x: 100,
            y: 120,
            width: 800,
            height: 600,
        },
        SavedWindow {
            exe_path: "C:\\Program Files\\BraveSoftware\\Brave-Browser\\Application\\brave.exe".to_string(),
            exe_name: "brave.exe".to_string(),
            title: "WhatsApp".to_string(),
            app_url: Some("https://web.whatsapp.com".to_string()),
            x: 920,
            y: 120,
            width: 900,
            height: 700,
        },
    ];
    let layout_json = serde_json::to_string(&layout).expect("serialize layout");
    let saved = db::upsert_workspace(&conn, "coding", &layout_json).expect("upsert_workspace");
    assert_eq!(saved.name, "coding");

    let found = db::find_workspace_by_name(&conn, "CODING")
        .expect("find_workspace_by_name")
        .expect("workspace exists");
    let decoded: Vec<SavedWindow> =
        serde_json::from_str(&found.layout_json).expect("deserialize layout");
    assert_eq!(decoded, layout);

    db::rename_workspace(&conn, found.id, "focus").expect("rename_workspace");
    let all = db::list_workspaces(&conn).expect("list_workspaces");
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].name, "focus");

    db::delete_workspace(&conn, found.id).expect("delete_workspace");
    assert!(db::list_workspaces(&conn).expect("list_workspaces").is_empty());

    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}
