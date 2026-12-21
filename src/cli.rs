use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process,
    process::Command,
};

pub(crate) fn handle_cli_command(command_args: &[String]) {
    match command_args {
        [cli, install] if cli == "cli" && install == "install" => {
            crate::global::deprecated_install()
        }
        [cli, global, rest @ ..] if cli == "cli" && global == "global" => {
            crate::global::handle(rest)
        }
        [cli, driver, rest @ ..] if cli == "cli" && driver == "driver" => {
            crate::driver::handle(rest)
        }
        [cli, init, rest @ ..] if cli == "cli" && init == "init" => run_init(rest),
        [cli, import, rest @ ..] if cli == "cli" && import == "import" => {
            crate::importer::handle(rest)
        }
        [cli, check, rest @ ..] if cli == "cli" && check == "check" => crate::check::handle(rest),
        [cli, docs] if cli == "cli" && docs == "docs" => crate::docs::handle_cli(None),
        [cli, docs, topic] if cli == "cli" && docs == "docs" => {
            crate::docs::handle_cli(Some(topic))
        }
        [cli, upgrade] if cli == "cli" && upgrade == "upgrade" => run_upgrade(),
        [cli, mcp] if cli == "cli" && mcp == "mcp" => run_mcp(),
        [cli, mcp, rest @ ..] if cli == "cli" && mcp == "mcp" => crate::mcp_install::handle(rest),
        [cli, sub, ..]
            if cli == "cli"
                && matches!(
                    sub.as_str(),
                    "bg" | "ps"
                        | "logs"
                        | "fg"
                        | "kill"
                        | "send"
                        | "wait"
                        | "restart"
                        | "prune"
                        | "__supervise"
                        | "__view"
                ) =>
        {
            crate::session::handle(command_args)
        }
        [cli, completion] if cli == "cli" && completion == "completion" => {
            print_completion_help();
        }
        [cli, completion, install]
            if cli == "cli" && completion == "completion" && install == "install" =>
        {
            run_completion_install(CompletionTarget::All)
        }
        [cli, completion, install, shell]
            if cli == "cli" && completion == "completion" && install == "install" =>
        {
            let target = match parse_completion_target(shell) {
                Some(target) => target,
                None => {
                    eprintln!(
                        "[fire] Invalid shell `{shell}`. Use one of: bash, zsh, fish, nushell, all."
                    );
                    process::exit(1);
                }
            };
            run_completion_install(target);
        }
        [cli] if cli == "cli" => print_cli_help(),
        _ => {
            eprintln!("[fire] Unknown cli command");
            eprintln!("Usage:");
            eprintln!("  fire cli global add|remove|list|prune|edit");
            eprintln!("  fire cli driver install <github-repo-url>");
            eprintln!("  fire cli init");
            eprintln!(
                "  fire cli import [package.json|Makefile|justfile|compose.yml|Cargo.toml]..."
            );
            eprintln!("  fire cli check [--global] [--format json] [--strict]");
            eprintln!("  fire cli docs [topic]");
            eprintln!("  fire cli upgrade");
            eprintln!("  fire cli completion install [bash|zsh|fish|nushell|all]");
            eprintln!("  fire cli mcp install [<host>] [--print]");
            eprintln!("  fire cli mcp uninstall <host> [--print]");
            eprintln!("  fire cli ps [-a|--all] [--exited] [--failed] [--stopped] | ps -i | logs [-f] <id> [lines] | fg <id> | send [--wait] <id> <text> | wait [--for REGEX] <id> | restart <id> | kill <id> [SIGNAL] | prune");
            process::exit(1);
        }
    }
}

fn run_mcp() {
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("[fire] Failed to start async runtime: {err}");
            process::exit(1);
        }
    };

    if let Err(err) = runtime.block_on(crate::mcp::serve_stdio()) {
        eprintln!("[fire] MCP server error: {err}");
        process::exit(1);
    }
}

#[derive(Default)]
struct InitArgs {
    file: Option<String>,
    namespace: Option<String>,
    namespace_description: Option<String>,
    group: Option<String>,
    yes: bool,
    force: bool,
    empty: bool,
}

/// The placeholder only helps an empty project: once commands were imported, the file fire just
/// created keeps `commands: {}` instead.
fn drop_example_command(path: &Path) {
    if let Ok(content) = fs::read_to_string(path) {
        let trimmed = content.replace(
            "commands:\n  example: echo \"hello world\"\n",
            "commands: {}\n",
        );
        if trimmed != content {
            let _ = fs::write(path, trimmed);
        }
    }
}

fn run_init(args: &[String]) {
    let mut args = parse_init_args(args).unwrap_or_else(|err| {
        eprintln!("[fire] {err}");
        eprintln!("Usage: {}", init_usage());
        process::exit(1);
    });
    let interactive = !args.yes && io::stdin().is_terminal();

    println!("Fire CLI Init");
    println!("----------------------------------------");
    println!("Create a fire config file for this directory.");
    println!();

    if interactive && args.file.is_none() {
        args.file = Some(prompt_base_file_name());
    }

    if interactive && args.namespace.is_none() {
        println!();
        println!("Namespace");
        println!("A namespace can separate companies or a full product/service.");
        args.namespace = Some(prompt_line("Namespace prefix (optional):"));
    }

    if interactive
        && args
            .namespace
            .as_deref()
            .is_some_and(|value| !value.is_empty())
        && args.namespace_description.is_none()
    {
        args.namespace_description = Some(prompt_line("Namespace description (optional):"));
    }

    if interactive && args.group.is_none() {
        println!();
        println!("Group");
        println!("A group can separate areas like backend, frontend, or data.");
        args.group = Some(prompt_line("Command group (optional):"));
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    if interactive
        && !args.empty
        && crate::importer::has_known_sources(&cwd)
        && !prompt_yes_no_default_yes("Import commands from detected project files? [Y/n]:")
    {
        args.empty = true;
    }
    let output_path = match init_project(
        &cwd,
        args.file.as_deref(),
        args.namespace.as_deref(),
        args.namespace_description.as_deref(),
        args.group.as_deref(),
        args.force,
    ) {
        Ok(path) => path,
        Err(failure) => {
            eprintln!(
                "[fire] {}{}",
                failure.error,
                if failure.already_exists {
                    "; pass --force to overwrite it"
                } else {
                    ""
                }
            );
            process::exit(1);
        }
    };

    let file_name = output_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if let Some(sibling) = sibling_with_other_extension(&cwd, file_name) {
        println!(
            "Note: '{sibling}' also exists here. Fire loads both files, and a command defined in both is reported as a duplicate."
        );
    }

    println!();
    println!("Created {file_name}");
    if !args.empty && crate::importer::import(&cwd, &[]) {
        drop_example_command(&output_path);
    }
    println!("Try `fire` to list the available commands.");
}

fn init_usage() -> &'static str {
    "fire cli init [--file <base>] [--namespace <prefix>] [--namespace-description <text>] [--group <name>] [--yes] [--empty] [--force]"
}

fn parse_init_args(values: &[String]) -> Result<InitArgs, String> {
    let mut args = InitArgs::default();
    let mut index = 0;
    while index < values.len() {
        let flag = values[index].as_str();
        match flag {
            "--yes" => args.yes = true,
            "--empty" => args.empty = true,
            "--force" => args.force = true,
            "--file" | "--namespace" | "--namespace-description" | "--group" => {
                index += 1;
                let value = values
                    .get(index)
                    .cloned()
                    .ok_or_else(|| format!("{flag} requires a value"))?;
                let slot = match flag {
                    "--file" => &mut args.file,
                    "--namespace" => &mut args.namespace,
                    "--namespace-description" => &mut args.namespace_description,
                    _ => &mut args.group,
                };
                if slot.replace(value).is_some() {
                    return Err(format!("{flag} may only be passed once"));
                }
            }
            _ => return Err(format!("Unknown init option `{flag}`")),
        }
        index += 1;
    }
    if args.namespace.as_deref().is_none_or(str::is_empty)
        && args
            .namespace_description
            .as_deref()
            .is_some_and(|value| !value.is_empty())
    {
        return Err("--namespace-description requires --namespace".to_string());
    }
    Ok(args)
}

pub(crate) struct InitFailure {
    pub(crate) path: PathBuf,
    pub(crate) error: String,
    pub(crate) already_exists: bool,
}

pub(crate) fn init_project(
    cwd: &Path,
    file: Option<&str>,
    namespace: Option<&str>,
    namespace_description: Option<&str>,
    group: Option<&str>,
    force: bool,
) -> Result<PathBuf, InitFailure> {
    let base = file.unwrap_or_default();
    let normalized = strip_known_yaml_suffixes(base);
    if !base.is_empty() && !is_valid_file_base(normalized) {
        return Err(InitFailure {
            path: cwd.join(base),
            error: format!("Invalid file base `{base}`. Use letters, numbers, '-' or '_' only."),
            already_exists: false,
        });
    }
    let output_path = cwd.join(file_name_from_base(base));
    if output_path.exists() && !force {
        return Err(InitFailure {
            error: format!("{} already exists", output_path.display()),
            path: output_path,
            already_exists: true,
        });
    }
    let content = build_init_yaml(
        optional_non_empty(namespace),
        optional_non_empty(namespace_description),
        optional_non_empty(group),
    );
    fs::write(&output_path, content).map_err(|err| InitFailure {
        error: format!("Failed to write {}: {err}", output_path.display()),
        path: output_path.clone(),
        already_exists: false,
    })?;
    Ok(output_path)
}

fn print_cli_help() {
    println!("Fire CLI Management v{}", crate::FIRE_VERSION);
    println!("Commands:");
    println!("  global   Register directories so their commands load from anywhere (add, remove, list, prune, edit)");
    println!("  driver   Install external CLI completion drivers from GitHub repositories (experimental)");
    println!("  init     Create a fire config and import detected project commands");
    println!("  import   Add commands from package.json, Makefile, justfile, Compose, or Cargo (experimental)");
    println!("  check    Validate fire files (--global, --format json, --strict; alias: validate)");
    println!("  docs     List or read the documentation embedded in this fire version");
    println!("  upgrade  Upgrade fire with Homebrew (brew installs only)");
    println!("  completion  Manage shell completion scripts");
    println!("  mcp      Start or configure the MCP server for supported agent hosts");
    println!("  bg       Deprecated: use fire --bg [-m \"note\"] [--new] <command>");
    println!("  ps [-a|--all] [--exited] [--failed] [--stopped] [--json]  List running sessions (all projects); flags show ended ones; --json for scripts");
    println!("  ps -i    Move through the sessions full screen: see their output, attach, restart, stop, remove");
    println!("  logs [-f|--follow] [--since OFFSET] <id> [lines]  Show the last lines of a session's output; -f keeps streaming it until the program exits (Ctrl+C stops following, it keeps running); --since prints only what came after OFFSET");
    println!("  fg <id>  Attach to a session (Ctrl+Z detaches, shell `fg` reattaches)");
    println!(
        "  send [--raw] [--wait | --wait-for REGEX] [--idle MS] [--timeout SECS] <id> <text>  Type a line into a session (--raw: exact keys, e.g. '\\x03'); --wait/--wait-for print the reply"
    );
    println!("  wait [--for REGEX] [--fail REGEX] [--idle MS] [--timeout SECS] [--since OFFSET] <id> [lines]  Block until the session exits (its exit code) or its output matches REGEX (0) or the --fail REGEX (1); 124 on timeout, it keeps running. Prints the output and `next: --since N`");
    println!("  restart [-m \"note\"] <id>  Stop a session if it runs and start its command again (same id, directory and note), waiting for `ready`");
    println!("  kill <id> [SIGNAL]  Stop a session (TERM, then KILL), or send SIGNAL (INT, HUP, USR1...)");
    println!("  prune    Remove every ended session (they go away on their own after 24 hours)");
}

fn print_completion_help() {
    println!("Fire CLI Completion v{}", crate::FIRE_VERSION);
    println!("Commands:");
    println!("  install [bash|zsh|fish|nushell|all]  Install completion scripts (default: all)");
}

fn run_upgrade() {
    if !is_brew_installation() {
        eprintln!(
            "[fire] `fire cli upgrade` is only supported when `fire` is installed via Homebrew."
        );
        process::exit(1);
    }

    run_checked("brew", &["update"]);
    run_checked("brew", &["upgrade", "fire"]);
    // Running sessions are never stopped: each supervisor keeps the binary that started it.
    crate::session::report_sessions_on_old_version(brew_installed_version("fire").as_deref());
}

/// The installed version of a Homebrew formula: the last one `brew list --versions` prints
/// (`fire 3.3.0`).
fn brew_installed_version(formula: &str) -> Option<String> {
    let output = Command::new("brew")
        .args(["list", "--versions", formula])
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .skip(1)
        .last()
        .map(str::to_string)
}

fn run_checked(cmd: &str, args: &[&str]) {
    let status = Command::new(cmd).args(args).status().unwrap_or_else(|err| {
        eprintln!("[fire] Failed to run `{cmd} {}`: {err}", args.join(" "));
        process::exit(1);
    });
    if !status.success() {
        process::exit(status.code().unwrap_or(1));
    }
}

fn is_brew_installation() -> bool {
    is_brew_formula_installed("fire")
}

fn is_brew_formula_installed(formula: &str) -> bool {
    let output = Command::new("brew")
        .args(["list", "--versions", formula])
        .output();
    let Ok(output) = output else {
        return false;
    };
    output.status.success()
}

fn prompt_base_file_name() -> String {
    loop {
        let value = prompt_line("Base file name (backend/common/database). Empty -> fire.yaml:");
        if value.is_empty() {
            return value;
        }

        let normalized = strip_known_yaml_suffixes(&value);
        if is_valid_file_base(normalized) {
            return value;
        }

        println!("Invalid base name. Use letters, numbers, '-' or '_' only.");
    }
}

fn prompt_line(label: &str) -> String {
    print!("{label} ");
    let _ = io::stdout().flush();

    let mut value = String::new();
    if io::stdin().read_line(&mut value).is_err() {
        return String::new();
    }
    value.trim_end_matches(['\r', '\n']).to_string()
}

fn prompt_yes_no_default_yes(label: &str) -> bool {
    loop {
        let value = prompt_line(label);
        match value.as_str() {
            "" | "y" | "Y" | "yes" | "YES" | "Yes" => return true,
            "n" | "N" | "no" | "NO" | "No" => return false,
            _ => println!("Please answer yes or no."),
        }
    }
}

fn strip_known_yaml_suffixes(value: &str) -> &str {
    value
        .strip_suffix(".fire.yml")
        .or_else(|| value.strip_suffix(".fire.yaml"))
        .or_else(|| value.strip_suffix(".yml"))
        .or_else(|| value.strip_suffix(".yaml"))
        .unwrap_or(value)
}

fn is_valid_file_base(value: &str) -> bool {
    !value.is_empty()
        && !value.contains('/')
        && !value.contains('\\')
        && !value.contains("..")
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
}

/// `.yaml` unless the user typed an explicit `.yml` suffix.
fn file_name_from_base(base: &str) -> String {
    if base.is_empty() {
        return "fire.yaml".to_string();
    }
    let extension = if base.ends_with(".yml") {
        "yml"
    } else {
        "yaml"
    };
    let normalized = strip_known_yaml_suffixes(base);
    format!("{normalized}.fire.{extension}")
}

/// The same config file with the other YAML extension, if it exists.
fn sibling_with_other_extension(cwd: &Path, file_name: &str) -> Option<String> {
    let other = if let Some(stem) = file_name.strip_suffix(".yaml") {
        format!("{stem}.yml")
    } else {
        format!("{}.yaml", file_name.strip_suffix(".yml")?)
    };
    cwd.join(&other).exists().then_some(other)
}

fn build_init_yaml(
    namespace_prefix: Option<&str>,
    namespace_description: Option<&str>,
    group: Option<&str>,
) -> String {
    let mut lines = Vec::new();
    lines.push(
        "# yaml-language-server: $schema=https://raw.githubusercontent.com/gbenm/fire/main/schemas/fire.schema.json"
            .to_string(),
    );
    lines.push("---".to_string());

    if let Some(prefix) = namespace_prefix {
        lines.push("namespace:".to_string());
        lines.push(format!("  prefix: {}", yaml_quote(prefix)));
        if let Some(description) = namespace_description {
            lines.push(format!("  description: {}", yaml_quote(description)));
        }
    }

    if let Some(group) = group {
        if namespace_prefix.is_some() {
            lines.push(String::new());
        }
        lines.push(format!("group: {}", yaml_quote(group)));
    }

    if namespace_prefix.is_some() || group.is_some() {
        lines.push(String::new());
    }
    lines.push("commands:".to_string());
    lines.push("  example: echo \"hello world\"".to_string());
    lines.push(String::new());

    lines.join("\n")
}

fn yaml_quote(value: &str) -> String {
    serde_json::to_string(value).expect("strings always serialize as JSON/YAML scalars")
}

fn optional_non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompletionTarget {
    Bash,
    Zsh,
    Fish,
    Nushell,
    All,
}

fn parse_completion_target(value: &str) -> Option<CompletionTarget> {
    match value {
        "bash" => Some(CompletionTarget::Bash),
        "zsh" => Some(CompletionTarget::Zsh),
        "fish" => Some(CompletionTarget::Fish),
        "nushell" => Some(CompletionTarget::Nushell),
        "all" => Some(CompletionTarget::All),
        _ => None,
    }
}

fn run_completion_install(target: CompletionTarget) {
    let home_dir = dirs::home_dir().unwrap_or_else(|| {
        eprintln!("[fire] Could not resolve HOME directory.");
        process::exit(1);
    });

    println!("Fire CLI Completion Install");
    println!("----------------------------------------");

    let mut installed_paths: Vec<PathBuf> = Vec::new();
    match target {
        CompletionTarget::Bash => {
            let path = install_bash_completion(&home_dir).unwrap_or_else(|err| {
                eprintln!("[fire] {err}");
                process::exit(1);
            });
            installed_paths.push(path);
        }
        CompletionTarget::Zsh => {
            let path = install_zsh_completion(&home_dir).unwrap_or_else(|err| {
                eprintln!("[fire] {err}");
                process::exit(1);
            });
            installed_paths.push(path);
        }
        CompletionTarget::Fish => {
            let path = install_fish_completion(&home_dir).unwrap_or_else(|err| {
                eprintln!("[fire] {err}");
                process::exit(1);
            });
            installed_paths.push(path);
        }
        CompletionTarget::Nushell => {
            let path = install_nushell_completion(&home_dir).unwrap_or_else(|err| {
                eprintln!("[fire] {err}");
                process::exit(1);
            });
            installed_paths.push(path);
        }
        CompletionTarget::All => {
            let zsh_path = install_zsh_completion(&home_dir).unwrap_or_else(|err| {
                eprintln!("[fire] {err}");
                process::exit(1);
            });
            installed_paths.push(zsh_path);

            let bash_path = install_bash_completion(&home_dir).unwrap_or_else(|err| {
                eprintln!("[fire] {err}");
                process::exit(1);
            });
            installed_paths.push(bash_path);

            if program_in_path("fish") {
                let fish_path = install_fish_completion(&home_dir).unwrap_or_else(|err| {
                    eprintln!("[fire] {err}");
                    process::exit(1);
                });
                installed_paths.push(fish_path);
            }

            if program_in_path("nu") {
                let nushell_path = install_nushell_completion(&home_dir).unwrap_or_else(|err| {
                    eprintln!("[fire] {err}");
                    process::exit(1);
                });
                installed_paths.push(nushell_path);
            }
        }
    }

    println!("Installed completion files:");
    for path in &installed_paths {
        println!("  - {}", path.display());
    }
    println!();
    println!("Open a new shell session (or source your shell rc file) to apply changes.");
}

fn install_fish_completion(home_dir: &Path) -> Result<PathBuf, String> {
    let completion_dir = xdg_config_dir()
        .unwrap_or_else(|| home_dir.join(".config"))
        .join("fish")
        .join("completions");
    fs::create_dir_all(&completion_dir)
        .map_err(|err| format!("Failed to create fish completion directory: {err}"))?;

    let completion_path = completion_dir.join("fire.fish");
    fs::write(&completion_path, fish_completion_script())
        .map_err(|err| format!("Failed to write fish completion script: {err}"))?;
    Ok(completion_path)
}

fn install_nushell_completion(home_dir: &Path) -> Result<PathBuf, String> {
    let config_dir = xdg_config_dir()
        .or_else(dirs::config_dir)
        .unwrap_or_else(|| home_dir.join(".config"))
        .join("nushell");
    fs::create_dir_all(&config_dir)
        .map_err(|err| format!("Failed to create Nushell config directory: {err}"))?;

    let config_path = config_dir.join("config.nu");
    upsert_managed_block_file(
        &config_path,
        nushell_block_start_marker(),
        nushell_block_end_marker(),
        nushell_completion_block(),
    )?;
    Ok(config_path)
}

fn xdg_config_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
}

fn program_in_path(program: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|directory| is_executable(&directory.join(program)))
    })
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

fn install_zsh_completion(home_dir: &Path) -> Result<PathBuf, String> {
    let completion_dir = home_dir.join(".zsh").join("completions");
    fs::create_dir_all(&completion_dir)
        .map_err(|err| format!("Failed to create zsh completion directory: {err}"))?;

    let completion_path = completion_dir.join("_fire");
    fs::write(&completion_path, zsh_completion_script())
        .map_err(|err| format!("Failed to write zsh completion script: {err}"))?;

    let zshrc_path = home_dir.join(".zshrc");
    upsert_managed_block_file(
        &zshrc_path,
        zsh_block_start_marker(),
        zsh_block_end_marker(),
        &zsh_completion_rc_block(),
    )?;

    Ok(completion_path)
}

fn install_bash_completion(home_dir: &Path) -> Result<PathBuf, String> {
    let completion_dir = home_dir
        .join(".local")
        .join("share")
        .join("bash-completion")
        .join("completions");
    fs::create_dir_all(&completion_dir)
        .map_err(|err| format!("Failed to create bash completion directory: {err}"))?;

    let completion_path = completion_dir.join("fire");
    fs::write(&completion_path, bash_completion_script())
        .map_err(|err| format!("Failed to write bash completion script: {err}"))?;

    let bashrc_path = home_dir.join(".bashrc");
    upsert_managed_block_file(
        &bashrc_path,
        bash_block_start_marker(),
        bash_block_end_marker(),
        &bash_completion_rc_block(),
    )?;

    Ok(completion_path)
}

fn upsert_managed_block_file(
    file_path: &Path,
    start_marker: &str,
    end_marker: &str,
    block: &str,
) -> Result<(), String> {
    let current = match fs::read_to_string(file_path) {
        Ok(current) => current,
        Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
        Err(err) => {
            return Err(format!(
                "Failed to read {} without replacing it: {err}",
                file_path.display()
            ))
        }
    };
    let updated = upsert_managed_block(&current, start_marker, end_marker, block);
    fs::write(file_path, updated)
        .map_err(|err| format!("Failed to update {}: {err}", file_path.display()))
}

fn upsert_managed_block(
    current: &str,
    start_marker: &str,
    end_marker: &str,
    block: &str,
) -> String {
    if let Some(start) = current.find(start_marker) {
        if let Some(end_relative) = current[start..].find(end_marker) {
            let end = start + end_relative + end_marker.len();
            let mut output = String::new();
            output.push_str(&current[..start]);
            if !output.ends_with('\n') && !output.is_empty() {
                output.push('\n');
            }
            output.push_str(block);
            output.push('\n');
            output.push_str(current[end..].trim_start_matches('\n'));
            return output;
        }
    }

    if current.trim().is_empty() {
        return format!("{block}\n");
    }

    format!("{}\n\n{block}\n", current.trim_end())
}

fn zsh_completion_script() -> &'static str {
    r#"#compdef fire

_fire_cli() {
  local -a lines
  local -a entries
  local line value note

  lines=("${(@f)$(fire __complete -- "${words[@]}")}")
  (( ${#lines[@]} == 0 )) && return 1

  for line in "${lines[@]}"; do
    if [[ "$line" == *$'\t'* ]]; then
      value="${line%%$'\t'*}"
      note="${line#*$'\t'}"
      entries+=("$value:$note")
    else
      entries+=("$line:")
    fi
  done

  # -V keeps fire's order (running sessions first, priority groups) instead of sorting.
  _describe -V 'fire commands' entries
}

compdef _fire_cli fire
"#
}

fn bash_completion_script() -> &'static str {
    r#"# shellcheck shell=bash
if type complete >/dev/null 2>&1; then
  complete -o nospace -C fire fire
fi
"#
}

fn fish_completion_script() -> &'static str {
    r#"function __fire_complete
  set -l words (commandline -xpc)
  set -l current (commandline -ct)
  command fire __complete -- $words "$current"
end

complete -c fire -f -k -a '(__fire_complete)'
"#
}

fn nushell_completion_block() -> &'static str {
    r#"# >>> fire completion (nushell) >>>
let fire_previous_completer = $env.config.completions.external.completer
let fire_completer = {|place: record|
  if (($place.command | get -o 0) == "fire") {
    ^fire __complete -- ...$place.command
    | lines
    | each {|line|
        let parts = ($line | split row --number 2 "\t")
        if (($parts | length) == 2) {
          {value: $parts.0, description: $parts.1}
        } else {
          {value: $parts.0}
        }
      }
  } else if ($fire_previous_completer != null) {
    do $fire_previous_completer $place
  } else {
    null
  }
}
$env.config.completions.external.completer = $fire_completer
# <<< fire completion (nushell) <<<"#
}

fn zsh_completion_rc_block() -> String {
    format!(
        "{}\nif [ -d \"$HOME/.zsh/completions\" ]; then\n  fpath=(\"$HOME/.zsh/completions\" $fpath)\nfi\nautoload -Uz compinit\ncompinit\n{}",
        zsh_block_start_marker(),
        zsh_block_end_marker()
    )
}

fn bash_completion_rc_block() -> String {
    format!(
        "{}\nif [ -f \"$HOME/.local/share/bash-completion/completions/fire\" ]; then\n  source \"$HOME/.local/share/bash-completion/completions/fire\"\nfi\n{}",
        bash_block_start_marker(),
        bash_block_end_marker()
    )
}

fn zsh_block_start_marker() -> &'static str {
    "# >>> fire completion (zsh) >>>"
}

fn zsh_block_end_marker() -> &'static str {
    "# <<< fire completion (zsh) <<<"
}

fn bash_block_start_marker() -> &'static str {
    "# >>> fire completion (bash) >>>"
}

fn bash_block_end_marker() -> &'static str {
    "# <<< fire completion (bash) <<<"
}

fn nushell_block_start_marker() -> &'static str {
    "# >>> fire completion (nushell) >>>"
}

fn nushell_block_end_marker() -> &'static str {
    "# <<< fire completion (nushell) <<<"
}

#[cfg(test)]
mod tests {
    use super::{
        bash_block_end_marker, bash_block_start_marker, build_init_yaml, file_name_from_base,
        is_valid_file_base, parse_completion_target, upsert_managed_block, zsh_completion_script,
        CompletionTarget,
    };

    #[test]
    fn empty_base_name_uses_fire_yaml() {
        assert_eq!(file_name_from_base(""), "fire.yaml");
    }

    #[test]
    fn base_name_generates_pattern_file_name() {
        assert_eq!(file_name_from_base("backend"), "backend.fire.yaml");
        assert_eq!(
            file_name_from_base("backend.fire.yaml"),
            "backend.fire.yaml"
        );
        assert_eq!(file_name_from_base("backend.yaml"), "backend.fire.yaml");
    }

    #[test]
    fn explicit_yml_extension_is_respected() {
        assert_eq!(file_name_from_base("backend.fire.yml"), "backend.fire.yml");
        assert_eq!(file_name_from_base("backend.yml"), "backend.fire.yml");
    }

    #[test]
    fn yaml_starts_document_after_schema_comment() {
        for yaml in [
            build_init_yaml(None, None, None),
            build_init_yaml(Some("ex"), Some("Example"), Some("backend")),
        ] {
            let mut lines = yaml.lines();
            assert!(lines
                .next()
                .unwrap()
                .starts_with("# yaml-language-server: $schema="));
            assert_eq!(lines.next(), Some("---"));
        }
    }

    #[test]
    fn validates_base_name() {
        assert!(is_valid_file_base("backend_api"));
        assert!(!is_valid_file_base("backend/api"));
        assert!(!is_valid_file_base(".."));
    }

    #[test]
    fn minimal_yaml_contains_example_command() {
        let yaml = build_init_yaml(None, None, None);
        assert!(yaml.contains("commands:"));
        assert!(yaml.contains("example: echo \"hello world\""));
    }

    #[test]
    fn yaml_contains_namespace_and_group_when_provided() {
        let yaml = build_init_yaml(Some("ex"), Some("Example"), Some("backend"));
        assert!(yaml.contains("namespace:"));
        assert!(yaml.contains("prefix: \"ex\""));
        assert!(yaml.contains("description: \"Example\""));
        assert!(yaml.contains("group: \"backend\""));
    }

    #[test]
    fn parses_completion_target() {
        assert_eq!(
            parse_completion_target("bash"),
            Some(CompletionTarget::Bash)
        );
        assert_eq!(parse_completion_target("zsh"), Some(CompletionTarget::Zsh));
        assert_eq!(
            parse_completion_target("fish"),
            Some(CompletionTarget::Fish)
        );
        assert_eq!(
            parse_completion_target("nushell"),
            Some(CompletionTarget::Nushell)
        );
        assert_eq!(parse_completion_target("all"), Some(CompletionTarget::All));
        assert_eq!(parse_completion_target("powershell"), None);
    }

    #[test]
    fn upsert_managed_block_appends_when_missing() {
        let block = format!(
            "{}\nsource ~/.bash_completion\n{}",
            bash_block_start_marker(),
            bash_block_end_marker()
        );
        let updated = upsert_managed_block(
            "export PATH=\"$PATH:/bin\"\n",
            bash_block_start_marker(),
            bash_block_end_marker(),
            &block,
        );
        assert!(updated.contains(bash_block_start_marker()));
        assert!(updated.contains("source ~/.bash_completion"));
    }

    #[test]
    fn upsert_managed_block_replaces_existing() {
        let old = format!(
            "{}\nold\n{}\n",
            bash_block_start_marker(),
            bash_block_end_marker()
        );
        let block = format!(
            "{}\nnew\n{}",
            bash_block_start_marker(),
            bash_block_end_marker()
        );
        let updated = upsert_managed_block(
            &old,
            bash_block_start_marker(),
            bash_block_end_marker(),
            &block,
        );
        assert!(!updated.contains("\nold\n"));
        assert!(updated.contains("\nnew\n"));
    }

    #[test]
    fn embedded_zsh_completion_script_contains_compdef() {
        let script = zsh_completion_script();
        assert!(script.contains("#compdef fire"));
        assert!(script.contains("compdef _fire_cli fire"));
    }
}
