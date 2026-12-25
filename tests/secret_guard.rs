use zeus::workspace::Workspace;

fn source() -> (tempfile::TempDir, std::path::PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir_all(source.join("config")).unwrap();
    std::fs::write(
        source.join("app.py"),
        "print('fine')\nTOKEN_NAME = 'sk-'  # short mention only\n",
    )
    .unwrap();
    std::fs::write(
        source.join("settings.py"),
        "OPENAI_API_KEY = \"sk-abcdefghijklmnopqrstuvwxyz0123456789\"\nDEBUG = True\n",
    )
    .unwrap();
    std::fs::write(
        source.join("deploy.pem.txt"),
        "-----BEGIN RSA PRIVATE KEY-----\nMIIEfixture\n-----END RSA PRIVATE KEY-----\n",
    )
    .unwrap();
    std::fs::write(
        source.join("aws.cfg"),
        "aws_access_key_id = AKIAIOSFODNN7EXAMPLE\n",
    )
    .unwrap();
    std::fs::write(
        source.join("config/.netrc"),
        "machine x login y password z\n",
    )
    .unwrap();
    std::fs::write(source.join("config/.npmrc"), "//registry/:_authToken=abc\n").unwrap();
    std::fs::write(source.join("cert.p12"), b"\x30\x82binary").unwrap();
    std::fs::write(source.join("terraform.tfstate"), "{}").unwrap();
    (temp, source)
}

#[test]
fn credential_filenames_are_excluded_from_snapshots() {
    let (temp, source) = source();
    let workspace = Workspace::snapshot(&source, &temp.path().join("candidate")).unwrap();
    let skipped = workspace.inventory.skipped.clone();
    for name in [
        "config/.netrc",
        "config/.npmrc",
        "cert.p12",
        "terraform.tfstate",
    ] {
        assert!(
            skipped.iter().any(|s| s == name),
            "{name} not skipped: {skipped:?}"
        );
        assert!(
            !temp.path().join("candidate").join(name).exists(),
            "{name} copied"
        );
        assert!(workspace.read(name).is_err());
    }
    assert!(workspace
        .inventory
        .entries
        .iter()
        .any(|e| e.path == "app.py"));
}

#[test]
fn secret_like_content_is_copied_but_never_shown_to_the_model() {
    let (temp, source) = source();
    let workspace = Workspace::snapshot(&source, &temp.path().join("candidate")).unwrap();
    // The verifier may still need these files, so the candidate keeps them.
    for name in ["settings.py", "deploy.pem.txt", "aws.cfg"] {
        assert!(
            temp.path().join("candidate").join(name).is_file(),
            "{name} missing from candidate"
        );
        let error = workspace.read(name).unwrap_err();
        assert!(error.contains("secret-like"), "{name}: {error}");
        assert!(!error.contains("sk-abcdefghijklmnopqrstuvwxyz0123456789"));
        assert!(!error.contains("AKIAIOSFODNN7EXAMPLE"));
        let entry = workspace
            .inventory
            .entries
            .iter()
            .find(|e| e.path == name)
            .unwrap();
        assert_eq!(entry.kind, "secret-like-text", "{name}");
    }
    // Ordinary text, including a short mention of a prefix, stays readable.
    let read = workspace.read("app.py").unwrap();
    assert!(read.content.contains("fine"));
    assert_eq!(
        workspace
            .inventory
            .entries
            .iter()
            .find(|e| e.path == "app.py")
            .unwrap()
            .kind,
        "text"
    );
}

#[test]
fn search_skips_secret_like_files_with_a_reason_and_no_excerpt() {
    let (temp, source) = source();
    let workspace = Workspace::snapshot(&source, &temp.path().join("candidate")).unwrap();
    let result = workspace.search("sk-", 50).unwrap();
    let matches = result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1, "{result}");
    assert_eq!(matches[0]["path"], "app.py");
    let skipped = result["skipped"].as_array().unwrap();
    let settings = skipped
        .iter()
        .find(|s| s["path"] == "settings.py")
        .unwrap_or_else(|| panic!("{result}"));
    assert!(settings["reason"].as_str().unwrap().contains("secret-like"));
    assert!(!result
        .to_string()
        .contains("sk-abcdefghijklmnopqrstuvwxyz0123456789"));
}

#[test]
fn mixed_case_credential_filenames_are_excluded_across_workspace_operations() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    std::fs::create_dir_all(source.join(".AWS")).unwrap();
    std::fs::create_dir_all(source.join(".SSH")).unwrap();
    std::fs::write(source.join("app.txt"), "marker-ordinary\n").unwrap();
    std::fs::write(
        source.join(".ENV"),
        "DATABASE_PASSWORD=marker-env-secret-value\n",
    )
    .unwrap();
    std::fs::write(source.join(".Env.local"), "LOCAL_TOKEN=marker-local-env\n").unwrap();
    std::fs::write(
        source.join("Credentials.json"),
        "{\"client_secret\":\"marker-cred-secret\"}\n",
    )
    .unwrap();
    std::fs::write(source.join("Auth.json"), "{\"token\":\"marker-auth\"}\n").unwrap();
    std::fs::write(source.join("ID_RSA"), "marker-id-rsa\n").unwrap();
    std::fs::write(source.join("server.PEM"), "marker-server-pem\n").unwrap();
    std::fs::write(source.join("api.KEY"), "marker-api-key\n").unwrap();
    std::fs::write(source.join(".AWS/config"), "marker-aws-config\n").unwrap();
    std::fs::write(source.join(".SSH/config"), "marker-ssh-config\n").unwrap();
    std::fs::write(source.join(".DS_Store"), "finder-metadata\n").unwrap();

    let expected_skipped = [
        ".ENV",
        ".Env.local",
        "Credentials.json",
        "Auth.json",
        "ID_RSA",
        "server.PEM",
        "api.KEY",
        ".AWS",
        ".SSH",
        ".DS_Store",
    ];

    // 1. inspect skips all mixed-case credential files and directories
    let inspected = zeus::workspace::inspect(&source).unwrap();
    assert_eq!(inspected.entries.len(), 1);
    assert_eq!(inspected.entries[0].path, "app.txt");
    for name in expected_skipped {
        assert!(
            inspected.skipped.iter().any(|s| s == name),
            "inspect did not skip {name}: {:?}",
            inspected.skipped
        );
    }

    // 2. snapshot does not copy any mixed-case credential files or directories
    let candidate = temp.path().join("candidate");
    let workspace = Workspace::snapshot(&source, &candidate).unwrap();
    assert_eq!(workspace.inventory.entries.len(), 1);
    assert_eq!(workspace.inventory.entries[0].path, "app.txt");
    for name in expected_skipped {
        assert!(
            workspace.inventory.skipped.iter().any(|s| s == name),
            "snapshot did not skip {name}: {:?}",
            workspace.inventory.skipped
        );
        assert!(!candidate.join(name).exists(), "{name} was copied");
    }

    // 3. read and write reject all mixed-case excluded paths
    for path in [
        ".ENV",
        ".Env.local",
        "Credentials.json",
        "Auth.json",
        "ID_RSA",
        "server.PEM",
        "api.KEY",
        ".AWS/config",
        ".SSH/config",
        ".DS_Store",
    ] {
        assert!(
            workspace.read(path).is_err(),
            "read should reject mixed-case excluded path {path}"
        );
        assert!(
            workspace.write(path, "overwritten", None).is_err(),
            "write should reject mixed-case excluded path {path}"
        );
    }

    // 4. search skips mixed-case excluded files even if created directly inside candidate
    std::fs::write(
        workspace.root.join(".ENV"),
        "DATABASE_PASSWORD=marker-env-secret-value\n",
    )
    .unwrap();
    std::fs::write(
        workspace.root.join("Credentials.json"),
        "{\"client_secret\":\"marker-cred-secret\"}\n",
    )
    .unwrap();
    std::fs::create_dir_all(workspace.root.join(".AWS")).unwrap();
    std::fs::write(workspace.root.join(".AWS/config"), "marker-aws-config\n").unwrap();

    let result = workspace.search("marker-", 50).unwrap();
    let matches = result["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1, "{result}");
    assert_eq!(matches[0]["path"], "app.txt");
    let serialized = result.to_string();
    assert!(!serialized.contains("marker-env-secret-value"));
    assert!(!serialized.contains("marker-cred-secret"));
    assert!(!serialized.contains("marker-aws-config"));
    let skipped = result["skipped"].as_array().unwrap();
    for path in [".ENV", "Credentials.json", ".AWS"] {
        assert!(
            skipped
                .iter()
                .any(|s| s["path"] == path && s["reason"] == "excluded or sensitive path"),
            "search did not record skipped {path}: {result}"
        );
    }
}
