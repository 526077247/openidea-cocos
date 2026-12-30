use super::*;
use openidea_plugin::{mock::MockHost, text::position};

const LOCAL_COMMANDS: [&str; 3] = ["cocos.find-usages", "cocos.reindex", "cocos.settings"];

#[test]
fn manifest_limits_permissions_and_actions_to_project_navigation() {
    use std::collections::HashSet;

    let manifest = include_str!("../plugin.toml")
        .parse::<toml_edit::DocumentMut>()
        .unwrap();
    assert_eq!(
        manifest["version"].as_str(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(manifest["name"].as_str(), Some("Cocos Creator Tools"));
    let capabilities = manifest["capabilities"].as_table().unwrap();
    let required: HashSet<_> = capabilities["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect();
    assert_eq!(required, HashSet::from(["project.read", "events"]));
    assert!(!capabilities.contains_key("optional"));
    let reasons = capabilities["reasons"].as_table().unwrap();
    assert_eq!(
        reasons.iter().map(|(key, _)| key).collect::<HashSet<_>>(),
        required
    );

    let contributions = manifest["contributes"].as_table().unwrap();
    for key in [
        "statusBar",
        "views",
        "toolsSubmenus",
        "runConfigurations",
        "keymaps",
    ] {
        assert!(!contributions.contains_key(key), "{key}");
    }
    let commands = contributions["commands"].as_array_of_tables().unwrap();
    let ids: HashSet<_> = commands.iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(ids, HashSet::from(LOCAL_COMMANDS));
    let schema: serde_json::Value =
        serde_json::from_str(include_str!("../settings.schema.json")).unwrap();
    let settings = schema["properties"].as_object().unwrap();
    assert_eq!(settings.len(), 1);
    assert!(settings.contains_key(&config().engine_setting));
    let menus = contributions["menus"].as_array_of_tables().unwrap();
    let slots: HashSet<_> = menus.iter().map(|m| m["menu"].as_str().unwrap()).collect();
    assert_eq!(
        slots,
        HashSet::from(["projectView.context", "editor.context"])
    );
    for menu in menus {
        assert_eq!(menu["command"].as_str(), Some(serialized::usage_command()));
    }
    for entry in commands.iter().chain(menus.iter()) {
        let when = entry["when"].as_str().unwrap();
        for condition in [
            "!unity.project",
            "cocos.project",
            "!cocos.nativeSupport",
            "workspaceContains:assets",
            "workspaceContains:package.json",
            "workspaceContains:tsconfig.json",
        ] {
            assert!(when.contains(condition), "{when}");
        }
        assert!(!when.contains("plugin."), "{when}");
    }
}

// Optional local corpus check. No engine sources are redistributed.
#[test]
fn engine_shader_corpus() {
    let Some(root) = std::env::var_os("COCOS_SHADER_FIXTURE") else {
        return;
    };
    let mock = MockHost::install();
    mock.add_dir("assets");
    mock.add_file("package.json", "{}");
    mock.set_setting("cocos.enginePath", r#""engine""#);
    let root = std::path::PathBuf::from(root);
    let mut dirs = vec![root.clone()];
    let mut files = Vec::new();
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                dirs.push(path);
            } else if has_extension(&path.to_string_lossy(), &config().shader_extensions) {
                let rel = normalize(&path.strip_prefix(&root).unwrap().to_string_lossy());
                let source = std::fs::read_to_string(&path).unwrap();
                mock.add_file(&format!("engine/{rel}"), &source);
                files.push((rel, source));
            }
        }
    }
    let mut plugin = Cocos::default();
    plugin.activate(&Context::default()).unwrap();
    assert!(!files.is_empty());
    for _ in 0..files.len().div_ceil(config().batch_size) {
        plugin.warm(&crate::discovery::timer("/project"));
    }
    let now = std::time::Instant::now();
    for (rel, text) in &files {
        let doc = Document {
            path: format!("/project/engine/{rel}"),
            language: format!(
                "cocos-{}",
                if rel.ends_with(".chunk") {
                    "program"
                } else {
                    "effect"
                }
            ),
            text: text.clone(),
            ..Default::default()
        };
        plugin.document_symbols(&doc);
        plugin.semantic_tokens(&doc);
        plugin.diagnostics(&doc);
        plugin.injections(&doc);
        complete(&mut plugin, &doc);
    }
    eprintln!(
        "Exercised {} engine shaders in {:?}",
        files.len(),
        now.elapsed()
    );
    let doc = Document {
        path: "/project/assets/local.chunk".into(),
        language: "cocos-program".into(),
        text: "#include <builtin/functionalities/fo".into(),
        ..Default::default()
    };
    assert!(
        complete(&mut plugin, &doc)
            .iter()
            .any(|name| name.ends_with("/fog"))
    );
    assert!(
        complete(
            &mut plugin,
            &document("assetManager.loadAny({path:'chunks/")
        )
        .is_empty()
    );
}

fn document(text: &str) -> Document {
    Document {
        path: "/project/assets/Test.ts".into(),
        language: "typescript".into(),
        text: text.into(),
        ..Default::default()
    }
}

fn complete(plugin: &mut Cocos, doc: &Document) -> Vec<String> {
    plugin
        .completion(doc, position(&doc.text, doc.text.len()), None)
        .into_iter()
        .map(|i| i.label)
        .collect()
}

#[test]
fn non_cocos_projects_are_inert() {
    let mock = MockHost::install();
    mock.add_file("package.json", "{}");
    let mut plugin = Cocos::default();
    plugin.activate(&Context::default()).unwrap();
    assert!(!plugin.has_project());
    let doc = document("class Foo { run() { this.");
    assert!(complete(&mut plugin, &doc).is_empty());
    let doc = indexing::Document {
        path: doc.path,
        text: doc.text,
        symbols: vec![],
    };
    assert!(plugin.index(&doc).definitions.is_empty());
    let ctx = mock.invocation();
    for command in LOCAL_COMMANDS {
        assert!(
            plugin
                .run_command(command, &ctx, Some("/project/assets/Test.ts"))
                .is_err(),
            "{command}"
        );
    }
    assert!(mock.opened_settings().is_empty());
    assert!(mock.timers().is_empty());
    assert_eq!(mock.opened_permissions(), 0);
}

#[test]
fn indexing_and_local_commands_work_with_only_required_permissions() {
    let mock = MockHost::install().with_capabilities(&["project.read", "events"]);
    mock.add_dir("assets");
    mock.add_file("package.json", "{}");
    mock.add_file(
        "assets/Hero.ts",
        "@ccclass('Hero') export class Hero extends Component {}",
    );
    mock.add_file(
        "assets/Hero.ts.meta",
        r#"{"uuid":"fc991dd7-0033-4b80-9d41-c8a86a702e59"}"#,
    );
    let scene = r#"[{"__type__":"fc9913XADNLgJ1ByKhqcC5Z"}]"#;
    mock.add_file("assets/Intro.scene", scene);
    let mut plugin = Cocos::default();
    plugin.activate(&mock.context("cocos.creator")).unwrap();
    let ctx = mock.invocation();
    let timer = discovery::timer("/project");
    plugin.handle_events(&[mock.fire_timer(&timer).unwrap()], &ctx);
    assert_eq!(
        complete(&mut plugin, &document("node.getComponent(H")),
        ["Hero"]
    );
    assert!(mock.timers().is_empty());
    plugin
        .run_command("cocos.find-usages", &ctx, Some("/project/assets/Hero.ts"))
        .unwrap();
    assert_eq!(
        mock.opened_locations(),
        [(
            "/project/assets/Intro.scene".to_owned(),
            0,
            scene.find("fc991").unwrap() as u32
        )]
    );
    plugin.run_command("cocos.settings", &ctx, None).unwrap();
    assert_eq!(mock.opened_settings(), [None]);
    plugin.run_command("cocos.reindex", &ctx, None).unwrap();
    assert!(mock.timers().contains_key(&timer));
    assert!(mock.requests().is_empty());
    assert!(mock.process_runs().is_empty());
    assert!(mock.notifications().is_empty());
    assert!(mock.project_notifications().is_empty());
    assert_eq!(mock.opened_permissions(), 0);
}

#[test]
fn an_explicit_creator_version_overrides_stale_generated_types() {
    let mock = MockHost::install();
    mock.add_dir("assets");
    mock.add_file(
        "tsconfig.json",
        r#"{"extends":"./temp/tsconfig.cocos.json"}"#,
    );
    mock.add_file("temp/tsconfig.cocos.json", "{}");
    let project = mock.invocation().project().unwrap();
    assert!(is_cocos(&project));
    for (version, supported) in [
        ("2.4.11", false),
        ("3.7.4", false),
        ("invalid", false),
        ("3.8.0", true),
        ("3.8.8", true),
        ("3.10.0", true),
    ] {
        let package = serde_json::json!({"creator":{"version":version}});
        mock.add_file("package.json", &format!("\u{feff}{package}"));
        assert_eq!(is_cocos(&project), supported, "{version}");
    }
}

#[test]
fn unity_wins_over_creator_even_with_case_insensitive_assets_and_both_manifests() {
    for marker in [
        "ProjectSettings/ProjectVersion.txt",
        "ProjectSettings/ProjectSettings.asset",
        "Packages/manifest.json",
    ] {
        let mock = MockHost::install();
        for dir in ["Assets", "assets", "ProjectSettings", "Packages"] {
            mock.add_dir(dir);
        }
        for path in [marker, "tsconfig.json", "temp/tsconfig.cocos.json"] {
            mock.add_file(path, "{}");
        }
        mock.add_file("package.json", r#"{"creator":{"version":"3.8.8"}}"#);
        mock.add_file("assets/Hero.ts", "@ccclass('Hero') export class Hero {}");
        let ctx = mock.invocation();
        let mut plugin = Cocos::default();
        plugin.activate(&Context::default()).unwrap();
        plugin.handle_events(
            &[
                Event::FileOpened("/project/assets/Hero.ts".into()),
                Event::FilesChanged(Default::default()),
                Event::Timer(crate::discovery::timer("/project")),
            ],
            &ctx,
        );
        assert!(!plugin.has_project(), "{marker}");
        assert!(complete(&mut plugin, &document("node.getComponent(H")).is_empty());
        assert!(
            plugin
                .index(&indexing::Document {
                    path: "/project/assets/Hero.ts".into(),
                    text: "export class Hero {}".into(),
                    symbols: vec![]
                })
                .definitions
                .is_empty()
        );
        for command in LOCAL_COMMANDS {
            assert!(
                plugin
                    .run_command(command, &ctx, Some("/project/assets/Hero.ts"))
                    .is_err(),
                "{command}"
            );
        }
        assert!(mock.requests().is_empty());
        assert!(mock.file_icons().is_empty());
        assert!(mock.project_notifications().is_empty());
        assert!(mock.notifications_with_actions().is_empty());
        assert!(mock.project_structure().is_none());
        assert!(mock.opened_settings().is_empty());
        assert!(mock.timers().is_empty());
    }
}

#[test]
fn marker_added_to_an_open_workspace_invalidates_cached_providers_and_icons() {
    let mock = MockHost::install();
    mock.add_dir("assets");
    mock.add_file("package.json", "{}");
    mock.add_file(
        "assets/Hero.ts",
        "@ccclass('Hero') export class Hero extends Component {}",
    );
    let mut plugin = Cocos::default();
    let doc = document("node.getComponent(H");
    assert!(complete(&mut plugin, &doc).is_empty());
    assert!(mock.project_notifications().is_empty());
    plugin.activate(&mock.context("cocos.creator")).unwrap();
    plugin.warm(&crate::discovery::timer("/project"));
    assert_eq!(complete(&mut plugin, &doc), ["Hero"]);
    assert!(!mock.file_icons().is_empty());
    assert!(mock.project_structure().is_none());
    assert!(mock.project_notifications().is_empty());
    mock.add_file(
        "ProjectSettings/ProjectVersion.txt",
        "m_EditorVersion: 6000",
    );
    mock.bump_project_generation("/project");
    assert!(complete(&mut plugin, &doc).is_empty());
    assert!(mock.file_icons().is_empty());
    assert!(!plugin.has_project());
    assert!(mock.project_structure().is_none());
}

#[test]
fn a_directory_delete_clears_its_contents_without_matching_similar_folders() {
    let mock = MockHost::install();
    mock.add_dir("assets");
    mock.add_file("package.json", "{}");
    mock.add_file(
        "assets/ui/Hero.ts",
        "@ccclass('Hero') export class Hero extends Component {}",
    );
    mock.add_file(
        "assets/ui2/Hero2.ts",
        "@ccclass('Hero2') export class Hero2 extends Component {}",
    );
    let mut plugin = Cocos::default();
    plugin.activate(&Context::default()).unwrap();
    plugin.warm(&crate::discovery::timer("/project"));
    let query = document("node.getComponent(H");
    assert_eq!(complete(&mut plugin, &query).len(), 2);
    for project in ["/unrelated", "/project"] {
        plugin.handle_events(
            &[Event::FilesChanged(openidea_plugin::FilesChanged {
                project: Some(project.into()),
                removed: vec!["/project/assets/ui".into()],
                ..Default::default()
            })],
            &mock.invocation(),
        );
        assert_eq!(
            complete(&mut plugin, &query).len(),
            if project == "/project" { 1 } else { 2 }
        );
    }
    assert_eq!(complete(&mut plugin, &query), ["Hero2"]);
}

#[test]
fn background_discovery_and_removal() {
    let mock = MockHost::install();
    mock.add_dir("assets");
    mock.add_file("tsconfig.json", "{}");
    mock.add_file(
        "assets/ui/Hero.ts",
        "@ccclass('Hero') export class Hero extends Component {}",
    );
    mock.add_file("assets/library/Hidden.ts", "export class Hidden {}");
    mock.add_file("assets/resources/ui/Star.png", "");
    mock.add_file(
        "engine/editor/assets/chunks/math/light.chunk",
        "float illuminate(float x) { return x; }",
    );
    mock.set_setting("cocos.enginePath", r#""engine""#);
    let mut plugin = Cocos::default();
    plugin.activate(&Context::default()).unwrap();
    let ctx = mock.invocation();
    let query = document("node.getComponent(H");
    assert!(complete(&mut plugin, &query).is_empty());
    plugin.handle_events(&[Event::Timer(crate::discovery::timer("/project"))], &ctx);
    assert_eq!(complete(&mut plugin, &query), ["Hero"]);
    assert_eq!(
        complete(&mut plugin, &document("resources.load('ui/S")),
        ["ui/Star"]
    );
    let shader = Document {
        language: "cocos-program".into(),
        path: "/project/assets/lighting.chunk".into(),
        text: "#include <math/li".into(),
        ..Default::default()
    };
    assert!(
        complete(&mut plugin, &shader)
            .iter()
            .any(|s| s.contains("light"))
    );
    let removed = openidea_plugin::FilesChanged {
        removed: vec!["assets/ui/Hero.ts".into()],
        created: vec![],
        modified: vec![],
        project: None,
        generation: None,
    };
    plugin.handle_events(&[Event::FilesChanged(removed)], &ctx);
    assert!(complete(&mut plugin, &query).is_empty());
}

#[test]
fn startup_respects_local_overrides_and_timer_ownership() {
    let mock = MockHost::install();
    mock.add_dir("assets");
    mock.add_file("package.json", "{}");
    mock.add_project("/second");
    mock.add_file(
        ".openidea/settings.toml",
        r#"
[plugins."cocos.creator"]
"cocos.enginePath" = "local-engine"
"#,
    );
    mock.set_setting("cocos.enginePath", r#""global-engine""#);
    let mut plugin = Cocos::default();
    plugin.activate(&mock.context("cocos.creator")).unwrap();
    assert!(mock.project_notifications().is_empty());
    let first = discovery::timer("/project");
    let second = discovery::timer("/second");
    assert!(mock.timers().contains_key(&first));
    assert!(mock.timers().contains_key(&second));
    plugin.handle_events(&[Event::Timer(first.clone())], &mock.invocation());
    assert!(plugin.projects["/project"].discovery.started);
    assert!(!plugin.projects["/second"].discovery.started);
    assert!(
        plugin.projects["/project"]
            .engine
            .iter()
            .all(|p| p.starts_with("local-engine/"))
    );
    assert!(mock.project_structure().is_none());
    plugin.handle_events(
        &[Event::ProjectClosed("/second".into())],
        &mock.invocation(),
    );
    assert!(!mock.timers().contains_key(&second));
    assert!(plugin.projects.contains_key("/project"));
}

#[test]
fn oversized_reference_sets_have_searchable_stable_indices() {
    let mock = MockHost::install();
    let names = (0..5100)
        .map(|index| format!("assets/test/{index}.prefab"))
        .collect::<Vec<_>>();
    mock.queue_pick_query("5099", None);
    mock.answer_next_prompt(Some(&["5099"]));
    assert_eq!(
        workbench::pick_one("References", &names).unwrap(),
        Some(5099)
    );
}

#[test]
fn host_indexer_feeds_definitions_and_respects_size_limit() {
    let mock = MockHost::install();
    mock.add_dir("assets");
    mock.add_file("package.json", "{}");
    let mut plugin = Cocos::default();
    let mut script = indexing::Document {
        path: "/project/assets/Player.ts".into(),
        text: "@ccclass('Player') export class Player extends Component {}".into(),
        symbols: vec![],
    };
    assert!(!plugin.index(&script).definitions.is_empty());
    let query = document("this.getComponent(Player)");
    let locations = plugin.definition(
        &query,
        position(&query.text, query.text.find("Player").unwrap() + 2),
    );
    assert_eq!(locations[0].path, script.path);
    script.text = "x".repeat(2 * 1024 * 1024 + 1);
    assert!(plugin.index(&script).definitions.is_empty());
}
