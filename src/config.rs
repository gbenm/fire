use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Component, Path, PathBuf},
    process::Command,
};

use serde::{
    de::{self, Visitor},
    Deserialize, Deserializer,
};

use crate::registry::{load_installed_directories, load_merged_namespaces};

#[derive(Debug, Clone, Default)]
pub(crate) struct LoadedConfig {
    pub(crate) files: Vec<FileConfig>,
    /// Namespaces merged with `fire cli global merge`: callable without the namespace word.
    pub(crate) merged_namespaces: BTreeSet<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceKind {
    Local,
    Global,
}

#[derive(Debug, Clone)]
pub(crate) struct FileConfig {
    pub(crate) source: SourceKind,
    pub(crate) project_dir: PathBuf,
    pub(crate) config_path: PathBuf,
    pub(crate) scope: FileScope,
    pub(crate) runtimes: BTreeMap<String, RuntimeConfig>,
    pub(crate) commands: BTreeMap<String, CommandEntry>,
}

#[derive(Debug, Clone)]
pub(crate) enum FileScope {
    Root,
    Namespace {
        namespace: String,
        namespace_description: String,
    },
    Group {
        group: String,
        group_description: String,
    },
    NamespaceGroup {
        namespace: String,
        namespace_description: String,
        group: String,
        group_description: String,
    },
}

#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
#[allow(clippy::large_enum_variant)]
pub(crate) enum CommandEntry {
    Shorthand(String),
    Spec(CommandSpec),
}

#[derive(Debug, Deserialize, Clone, Default)]
pub(crate) struct CommandSpec {
    #[serde(default)]
    pub(crate) description: String,
    /// External CLI executable. Its arguments are forwarded without shell parsing or rewriting.
    #[serde(default)]
    pub(crate) driver: String,
    #[serde(default)]
    pub(crate) before: String,
    /// Fire command paths that must complete before this command.
    #[serde(default)]
    pub(crate) needs: Vec<String>,
    /// Run this command's `needs` concurrently.
    #[serde(default)]
    pub(crate) parallel: bool,
    #[serde(default)]
    pub(crate) placeholder: String,
    #[serde(default)]
    pub(crate) on_unused_args: String,
    #[serde(default)]
    pub(crate) compute: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) macros: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) dir: DirSetting,
    #[serde(default)]
    pub(crate) check: String,
    #[serde(default)]
    pub(crate) runner: RunnerSetting,
    #[serde(default)]
    pub(crate) fallback_runner: RunnerSetting,
    /// Interpreter for every shell snippet (`exec`, shell `compute`, `before`, `check`) and for
    /// launching the runner. Empty means `sh`.
    #[serde(default)]
    pub(crate) shell: String,
    #[serde(default)]
    pub(crate) env_file: EnvFileSetting,
    #[serde(default)]
    pub(crate) environment: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub(crate) exec: Option<CommandAction>,
    #[serde(default)]
    pub(crate) run: Option<CommandAction>,
    #[serde(default)]
    pub(crate) eval: Option<CommandAction>,
    #[serde(default)]
    pub(crate) commands: BTreeMap<String, CommandEntry>,
    /// `false` keeps the command (and its subcommands) away from agents using the MCP server.
    #[serde(default)]
    pub(crate) agents: Option<bool>,
    /// `false` runs the command directly even in a terminal, never inside a session.
    #[serde(default)]
    pub(crate) session: Option<bool>,
    /// `true` marks servers, watchers and workers: without a terminal (agents, scripts) the
    /// command starts as a detached session instead of blocking the caller.
    #[serde(default)]
    pub(crate) long_running: Option<bool>,
    /// Regex that shows up in the output once the command is up (e.g. a server listening):
    /// starting it detached waits for it. Inherited by subcommands.
    #[serde(default)]
    pub(crate) ready: Option<String>,
    /// Regex that shows up in the output when the command failed (e.g. `rollback|failed`):
    /// waits on it (for `ready`, or until it exits) end early with a failure. Inherited.
    #[serde(default)]
    pub(crate) fail: Option<String>,
}

#[derive(Debug, Deserialize, Clone, Default)]
pub(crate) struct RuntimeConfig {
    #[serde(default)]
    pub(crate) sdk: String,
    #[serde(default)]
    pub(crate) runner: RunnerSetting,
    #[serde(default)]
    pub(crate) check: String,
    #[serde(default)]
    pub(crate) fallback_runner: RunnerSetting,
    #[serde(default)]
    pub(crate) paths: Vec<String>,
}

/// `runner` / `fallback_runner`: a command written by hand, or a container object that fire
/// turns into one (`<engine> run --rm -i ... <image> [command]`).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RunnerSetting {
    Text(String),
    Container(Box<ContainerRunner>),
}

impl Default for RunnerSetting {
    fn default() -> Self {
        Self::Text(String::new())
    }
}

impl RunnerSetting {
    pub(crate) fn is_empty(&self) -> bool {
        matches!(self, Self::Text(value) if value.trim().is_empty())
    }
}

impl<'de> Deserialize<'de> for RunnerSetting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct RunnerVisitor;

        impl<'de> Visitor<'de> for RunnerVisitor {
            type Value = RunnerSetting;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a runner command or a container object with `image`")
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RunnerSetting::default())
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(RunnerSetting::default())
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                RunnerSetting::deserialize(deserializer)
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(RunnerSetting::Text(value.to_string()))
            }

            fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
            where
                A: de::MapAccess<'de>,
            {
                let container =
                    ContainerRunner::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(RunnerSetting::Container(Box::new(container)))
            }
        }

        deserializer.deserialize_any(RunnerVisitor)
    }
}

/// Container object for `runner` / `fallback_runner`, with Docker Compose key names. It only
/// generates a string runner; see `container::generate`.
#[derive(Debug, Deserialize, Clone, Default, PartialEq)]
pub(crate) struct ContainerRunner {
    #[serde(default)]
    pub(crate) image: String,
    #[serde(default)]
    pub(crate) engine: Option<String>,
    #[serde(default)]
    pub(crate) tty: bool,
    #[serde(default)]
    pub(crate) command: Option<String>,
    #[serde(default)]
    pub(crate) volumes: Option<Vec<String>>,
    #[serde(default)]
    pub(crate) working_dir: Option<String>,
    #[serde(default)]
    pub(crate) environment: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) user: Option<String>,
    #[serde(default)]
    pub(crate) network: Option<String>,
    #[serde(default)]
    pub(crate) network_mode: Option<String>,
    #[serde(default)]
    pub(crate) args: Vec<String>,
    /// Unknown keys, reported when the runner is generated (a typo here must not make the
    /// whole file unreadable).
    #[serde(flatten)]
    pub(crate) unknown: BTreeMap<String, de::IgnoredAny>,
}

#[derive(Debug, Deserialize, Clone)]
#[serde(untagged)]
pub(crate) enum CommandAction {
    Single(String),
    Multiple(Vec<String>),
}

#[derive(Debug, Deserialize, Clone, Default)]
struct FireFileRaw {
    #[serde(default)]
    group: GroupSetting,
    #[serde(default)]
    description: String,
    #[serde(default)]
    namespace: Option<NamespaceRaw>,
    #[serde(default)]
    before: String,
    #[serde(default)]
    placeholder: String,
    #[serde(default)]
    on_unused_args: String,
    #[serde(default)]
    compute: BTreeMap<String, String>,
    #[serde(default)]
    macros: BTreeMap<String, String>,
    #[serde(default)]
    dir: DirSetting,
    #[serde(default)]
    check: String,
    #[serde(default)]
    runner: RunnerSetting,
    #[serde(default)]
    fallback_runner: RunnerSetting,
    #[serde(default)]
    shell: String,
    #[serde(default)]
    env_file: EnvFileSetting,
    #[serde(default)]
    environment: Option<BTreeMap<String, String>>,
    #[serde(default)]
    session: Option<bool>,
    #[serde(default)]
    long_running: Option<bool>,
    #[serde(default)]
    include: Vec<String>,
    /// Independent project directories: their commands run as from their own directory.
    #[serde(default)]
    projects: Vec<String>,
    #[serde(default)]
    runtimes: BTreeMap<String, RuntimeConfig>,
    #[serde(default)]
    commands: BTreeMap<String, CommandEntry>,
    #[serde(flatten)]
    _extra: BTreeMap<String, serde::de::IgnoredAny>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum EnvFileSetting {
    #[default]
    Unset,
    Null,
    Paths(Vec<String>),
}

impl<'de> Deserialize<'de> for EnvFileSetting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            One(String),
            Many(Vec<String>),
        }
        match Option::<Raw>::deserialize(deserializer)? {
            None => Ok(Self::Null),
            Some(Raw::One(value)) => Ok(Self::Paths(vec![value])),
            Some(Raw::Many(values)) => Ok(Self::Paths(values)),
        }
    }
}

/// `namespace: tools` is shorthand for `namespace: { prefix: tools }`.
#[derive(Debug, Clone, Default)]
struct NamespaceRaw {
    prefix: String,
    description: String,
}

impl<'de> Deserialize<'de> for NamespaceRaw {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Spec {
            #[serde(default)]
            prefix: String,
            #[serde(default)]
            description: String,
        }
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Prefix(String),
            Spec(Spec),
        }
        Ok(match Raw::deserialize(deserializer)? {
            Raw::Prefix(prefix) => Self {
                prefix,
                description: String::new(),
            },
            Raw::Spec(spec) => Self {
                prefix: spec.prefix,
                description: spec.description,
            },
        })
    }
}

#[derive(Debug, Clone)]
struct NamespaceScope {
    prefix: String,
    description: String,
}

#[derive(Debug, Clone)]
struct ParsedFireFile {
    path: PathBuf,
    raw: FireFileRaw,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) enum DirSetting {
    #[default]
    Unset,
    Null,
    Path(String),
}

impl<'de> Deserialize<'de> for DirSetting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct DirSettingVisitor;

        impl<'de> Visitor<'de> for DirSettingVisitor {
            type Value = DirSetting;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string path or null")
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(DirSetting::Null)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(DirSetting::Null)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                DirSetting::deserialize(deserializer)
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(DirSetting::Path(value.to_string()))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(DirSetting::Path(value))
            }
        }

        deserializer.deserialize_any(DirSettingVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
enum GroupSetting {
    #[default]
    Unset,
    Null,
    Value(String),
}

impl<'de> Deserialize<'de> for GroupSetting {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct GroupSettingVisitor;

        impl<'de> Visitor<'de> for GroupSettingVisitor {
            type Value = GroupSetting;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a group name or null")
            }

            fn visit_unit<E>(self) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(GroupSetting::Null)
            }

            fn visit_none<E>(self) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(GroupSetting::Null)
            }

            fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
            where
                D: Deserializer<'de>,
            {
                GroupSetting::deserialize(deserializer)
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(GroupSetting::Value(value.to_string()))
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(GroupSetting::Value(value))
            }
        }

        deserializer.deserialize_any(GroupSettingVisitor)
    }
}

impl DirSetting {
    pub(crate) fn non_empty_path(&self) -> Option<&str> {
        match self {
            DirSetting::Path(value) => {
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed)
                }
            }
            DirSetting::Unset | DirSetting::Null => None,
        }
    }

    fn is_effectively_empty(&self) -> bool {
        match self {
            DirSetting::Unset => true,
            DirSetting::Path(value) => value.trim().is_empty(),
            DirSetting::Null => false,
        }
    }
}

impl FireFileRaw {
    fn command_defaults(&self) -> CommandSpec {
        CommandSpec {
            before: self.before.clone(),
            placeholder: self.placeholder.clone(),
            on_unused_args: self.on_unused_args.clone(),
            compute: self.compute.clone(),
            macros: self.macros.clone(),
            dir: self.dir.clone(),
            check: self.check.clone(),
            runner: self.runner.clone(),
            fallback_runner: self.fallback_runner.clone(),
            shell: self.shell.clone(),
            env_file: self.env_file.clone(),
            environment: self.environment.clone(),
            session: self.session,
            long_running: self.long_running,
            ..CommandSpec::default()
        }
    }
}

impl CommandEntry {
    pub(crate) fn description(&self) -> Option<&str> {
        match self {
            CommandEntry::Shorthand(_) => None,
            CommandEntry::Spec(spec) => Some(spec.description.as_str()),
        }
    }

    pub(crate) fn execution_commands(&self) -> Option<Vec<String>> {
        match self {
            CommandEntry::Shorthand(value) => Some(vec![value.clone()]),
            CommandEntry::Spec(spec) => spec
                .exec
                .as_ref()
                .or(spec.run.as_ref())
                .map(CommandAction::as_vec),
        }
    }

    pub(crate) fn needs(&self) -> &[String] {
        match self {
            CommandEntry::Shorthand(_) => &[],
            CommandEntry::Spec(spec) => &spec.needs,
        }
    }

    pub(crate) fn parallel_needs(&self) -> bool {
        matches!(self, CommandEntry::Spec(spec) if spec.parallel)
    }

    pub(crate) fn is_runnable(&self) -> bool {
        match self {
            CommandEntry::Shorthand(_) => true,
            CommandEntry::Spec(spec) => {
                spec.exec.is_some()
                    || spec.run.is_some()
                    || spec.eval.is_some()
                    || !spec.driver.is_empty()
            }
        }
    }

    /// Whether this entry itself allows agents. Callers must also check ancestors: `agents: false`
    /// on a group applies to everything below it.
    pub(crate) fn allows_agents(&self) -> bool {
        self.spec().and_then(|spec| spec.agents) != Some(false)
    }

    pub(crate) fn subcommands(&self) -> Option<&BTreeMap<String, CommandEntry>> {
        match self {
            CommandEntry::Shorthand(_) => None,
            CommandEntry::Spec(spec) => Some(&spec.commands),
        }
    }

    pub(crate) fn evaluation_expressions(&self) -> Option<Vec<String>> {
        match self {
            CommandEntry::Shorthand(_) => None,
            CommandEntry::Spec(spec) => spec.eval.as_ref().map(CommandAction::as_vec),
        }
    }

    pub(crate) fn spec(&self) -> Option<&CommandSpec> {
        match self {
            CommandEntry::Shorthand(_) => None,
            CommandEntry::Spec(spec) => Some(spec),
        }
    }

    pub(crate) fn driver(&self) -> Option<&str> {
        self.spec()
            .map(|spec| spec.driver.as_str())
            .filter(|driver| !driver.is_empty())
    }
}

impl CommandAction {
    pub(crate) fn as_vec(&self) -> Vec<String> {
        match self {
            CommandAction::Single(command) => vec![command.clone()],
            CommandAction::Multiple(commands) => commands.clone(),
        }
    }
}

pub(crate) fn load_config() -> LoadedConfig {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    load_config_from(&cwd)
}

pub(crate) fn load_config_from(cwd: &Path) -> LoadedConfig {
    let mut loaded = LoadedConfig::default();
    let project_root = local_project_root_from(cwd);

    // Local project commands.
    loaded
        .files
        .extend(load_local_file_configs(&project_root, SourceKind::Local));

    // Global installed directories. No implicit namespace here:
    // files without namespace/group stay as direct global commands.
    let installed_dirs = load_installed_directories();
    for directory in installed_dirs {
        if directory == project_root {
            continue;
        }
        loaded
            .files
            .extend(load_global_file_configs(&directory, SourceKind::Global));
    }
    dedupe_files(&mut loaded.files);
    loaded.merged_namespaces = load_merged_namespaces().into_iter().collect();

    loaded
}

/// Keeps the first copy of a config file loaded twice in the same scope: a project can also be
/// registered itself, or be the local directory too. Copies in different scopes stay (a project
/// without a namespace is local on its own and takes its parent's through `projects`), since
/// they can't collide.
fn dedupe_files(files: &mut Vec<FileConfig>) {
    let mut seen = BTreeSet::new();
    files.retain(|file| {
        let path = fs::canonicalize(&file.config_path).unwrap_or_else(|_| file.config_path.clone());
        let group = match &file.scope {
            FileScope::Group { group, .. } | FileScope::NamespaceGroup { group, .. } => {
                Some(group.clone())
            }
            FileScope::Root | FileScope::Namespace { .. } => None,
        };
        seen.insert((path, file.scope.namespace().map(str::to_string), group))
    });
}

/// Loads the same effective configuration used by command resolution, without emitting the
/// execution-time "skipping" messages that would corrupt `fire cli check --format json`.
pub(crate) fn load_config_for_check(cwd: &Path, include_global: bool) -> LoadedConfig {
    let mut loaded = LoadedConfig::default();
    let project_root = local_project_root_for_check(cwd);
    loaded.files.extend(load_directory_file_configs(
        &project_root,
        SourceKind::Local,
        DefaultNamespaceMode::DirectoryFallback,
        false,
    ));
    if include_global {
        for directory in load_installed_directories() {
            if directory != project_root {
                loaded.files.extend(load_directory_file_configs(
                    &directory,
                    SourceKind::Global,
                    DefaultNamespaceMode::ExplicitOnly,
                    false,
                ));
            }
        }
        loaded.merged_namespaces = load_merged_namespaces().into_iter().collect();
    }
    dedupe_files(&mut loaded.files);
    loaded
}

/// Directory whose files load as local commands: the git root when its config sets a
/// namespace, else the current directory.
pub(crate) fn local_project_root() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    local_project_root_from(&cwd)
}

pub(crate) fn local_project_root_from(cwd: &Path) -> PathBuf {
    detect_git_root(cwd, true).unwrap_or_else(|| cwd.to_path_buf())
}

pub(crate) fn local_project_root_for_check(cwd: &Path) -> PathBuf {
    detect_git_root(cwd, false).unwrap_or_else(|| cwd.to_path_buf())
}

/// Files a registered directory contributes, scoped as when loaded globally.
pub(crate) fn global_directory_files(directory: &Path) -> Vec<FileConfig> {
    load_global_file_configs(directory, SourceKind::Global)
}

/// The `fire.y(a)ml` / `*.fire.y(a)ml` files directly in `directory`.
pub(crate) fn directory_config_files(directory: &Path) -> Vec<PathBuf> {
    discover_config_files(directory)
}

impl FileScope {
    pub(crate) fn namespace(&self) -> Option<&str> {
        match self {
            FileScope::Namespace { namespace, .. }
            | FileScope::NamespaceGroup { namespace, .. } => Some(namespace),
            FileScope::Root | FileScope::Group { .. } => None,
        }
    }
}

pub(crate) fn local_implicit_namespace(config: &LoadedConfig) -> Option<String> {
    let namespaces: BTreeSet<String> = config
        .files
        .iter()
        .filter(|file| file.source == SourceKind::Local)
        .filter_map(|file| match &file.scope {
            FileScope::Namespace { namespace, .. } => Some(namespace.clone()),
            FileScope::NamespaceGroup { namespace, .. } => Some(namespace.clone()),
            FileScope::Root | FileScope::Group { .. } => None,
        })
        .collect();

    if namespaces.len() == 1 {
        namespaces.into_iter().next()
    } else {
        None
    }
}

/// Namespaces whose commands and groups can be called without the namespace word: the local
/// implicit namespace, and the merged ones for first words nothing else takes.
pub(crate) struct ImplicitNamespaces {
    local: Option<String>,
    merged: BTreeSet<String>,
    /// First words reachable without merging. A merged namespace never takes them, so merging
    /// can't change what an existing invocation runs.
    taken: BTreeSet<String>,
}

impl ImplicitNamespaces {
    pub(crate) fn of(config: &LoadedConfig) -> Self {
        let local = local_implicit_namespace(config);
        let mut taken: BTreeSet<String> = BTreeSet::from(["cli".to_string()]);
        for file in &config.files {
            match &file.scope {
                FileScope::Root => taken.extend(file.commands.keys().cloned()),
                FileScope::Group { group, .. } => {
                    taken.insert(group.clone());
                }
                FileScope::Namespace { namespace, .. } => {
                    taken.insert(namespace.clone());
                    if local.as_deref() == Some(namespace.as_str()) {
                        taken.extend(file.commands.keys().cloned());
                    }
                }
                FileScope::NamespaceGroup {
                    namespace, group, ..
                } => {
                    taken.insert(namespace.clone());
                    if local.as_deref() == Some(namespace.as_str()) {
                        taken.insert(group.clone());
                    }
                }
            }
        }
        let merged = config
            .merged_namespaces
            .iter()
            .filter(|namespace| local.as_deref() != Some(namespace.as_str()))
            .cloned()
            .collect();
        Self {
            local,
            merged,
            taken,
        }
    }

    pub(crate) fn is_local(&self, namespace: &str) -> bool {
        self.local.as_deref() == Some(namespace)
    }

    /// Whether `fire <first_word> ...` may resolve inside `namespace` without its prefix.
    pub(crate) fn allows(&self, namespace: &str, first_word: &str) -> bool {
        self.is_local(namespace) || self.allows_merged(namespace, first_word)
    }

    /// Like `allows`, but only through merging (not the local implicit namespace).
    pub(crate) fn allows_merged(&self, namespace: &str, first_word: &str) -> bool {
        self.merged.contains(namespace) && !self.taken.contains(first_word)
    }

    /// Commands and groups that merged namespaces add at the root, by name (first one wins).
    pub(crate) fn merged_entries<'a>(&self, config: &'a LoadedConfig) -> Vec<MergedEntry<'a>> {
        let mut entries: BTreeMap<&'a str, MergedEntry<'a>> = BTreeMap::new();
        for file in &config.files {
            match &file.scope {
                FileScope::Namespace { namespace, .. } => {
                    for (name, command) in &file.commands {
                        if self.allows_merged(namespace, name) {
                            entries.entry(name).or_insert(MergedEntry {
                                name,
                                namespace,
                                command: Some(command),
                                group_description: "",
                            });
                        }
                    }
                }
                FileScope::NamespaceGroup {
                    namespace,
                    group,
                    group_description,
                    ..
                } if self.allows_merged(namespace, group) => {
                    let entry = entries.entry(group).or_insert(MergedEntry {
                        name: group,
                        namespace,
                        command: None,
                        group_description,
                    });
                    if entry.group_description.trim().is_empty() {
                        entry.group_description = group_description;
                    }
                }
                _ => {}
            }
        }
        entries.into_values().collect()
    }
}

/// A root entry added by a merged namespace: a command (`command`) or a group.
pub(crate) struct MergedEntry<'a> {
    pub(crate) name: &'a str,
    pub(crate) namespace: &'a str,
    pub(crate) command: Option<&'a CommandEntry>,
    pub(crate) group_description: &'a str,
}

impl MergedEntry<'_> {
    /// `acme · <description>`, or just `acme`.
    pub(crate) fn label(&self, description: Option<&str>) -> String {
        match description.map(str::trim).filter(|text| !text.is_empty()) {
            Some(text) => format!("{} · {text}", self.namespace),
            None => self.namespace.to_string(),
        }
    }
}

fn detect_git_root(cwd: &Path, report_errors: bool) -> Option<PathBuf> {
    if !cwd.exists() {
        return None;
    }

    let output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(cwd)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let path_str = String::from_utf8(output.stdout).ok()?;
    let path = PathBuf::from(path_str.trim());

    // Check if git root has ANY fire config.
    let config_files = discover_config_files(&path);
    if config_files.is_empty() {
        return None;
    }

    // Check if any of the root config files defines a namespace.
    let raw = parse_raw_files(&config_files, report_errors);
    let has_explicit_namespace = select_directory_explicit_namespace(&raw).is_some();

    if has_explicit_namespace {
        return Some(path);
    }

    None
}

fn load_local_file_configs(cwd: &Path, source: SourceKind) -> Vec<FileConfig> {
    load_directory_file_configs(cwd, source, DefaultNamespaceMode::DirectoryFallback, true)
}

fn load_global_file_configs(directory: &Path, source: SourceKind) -> Vec<FileConfig> {
    load_directory_file_configs(directory, source, DefaultNamespaceMode::ExplicitOnly, true)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DefaultNamespaceMode {
    DirectoryFallback,
    ExplicitOnly,
}

fn load_directory_file_configs(
    base_dir: &Path,
    source: SourceKind,
    namespace_mode: DefaultNamespaceMode,
    report_errors: bool,
) -> Vec<FileConfig> {
    load_project_file_configs(base_dir, source, namespace_mode, report_errors, true, None)
}

/// The files of the directory `base_dir` and its `include`s, plus with `follow_projects` its
/// `projects`. A project gets `inherited`, its parent's namespace, when it has none of its own.
fn load_project_file_configs(
    base_dir: &Path,
    source: SourceKind,
    namespace_mode: DefaultNamespaceMode,
    report_errors: bool,
    follow_projects: bool,
    inherited: Option<&NamespaceScope>,
) -> Vec<FileConfig> {
    let root_paths = discover_config_files(base_dir);
    let root_raw = parse_raw_files(&root_paths, report_errors);
    let explicit_namespace =
        select_directory_explicit_namespace(&root_raw).or_else(|| inherited.cloned());

    let default_namespace = match namespace_mode {
        _ if explicit_namespace.is_some() => explicit_namespace
            .as_ref()
            .map(|namespace| namespace.prefix.clone()),
        DefaultNamespaceMode::DirectoryFallback => {
            Some(select_local_default_namespace_prefix(&root_raw, base_dir))
        }
        DefaultNamespaceMode::ExplicitOnly => None,
    };

    let include_dirs = resolve_include_directories(base_dir, &root_raw, report_errors);
    let include_paths = discover_config_files_from_dirs(&include_dirs);
    let include_raw = parse_raw_files(&include_paths, report_errors);

    let mut files = to_file_configs(
        &root_raw,
        source,
        base_dir,
        default_namespace.as_deref(),
        None,
    );
    files.extend(to_file_configs(
        &include_raw,
        source,
        base_dir,
        default_namespace.as_deref(),
        explicit_namespace.as_ref(),
    ));
    if follow_projects {
        let namespace = explicit_namespace.clone().or_else(|| {
            default_namespace.map(|prefix| NamespaceScope {
                prefix,
                description: String::new(),
            })
        });
        for project in resolve_project_directories(base_dir, &root_raw, report_errors) {
            files.extend(load_project_file_configs(
                &project,
                source,
                DefaultNamespaceMode::ExplicitOnly,
                report_errors,
                false,
                namespace.as_ref(),
            ));
        }
    }
    files
}

/// `projects` directories that exist. A missing one is skipped silently: not every repo of a
/// workspace is cloned everywhere (`fire cli check` warns about it).
fn resolve_project_directories(
    base_dir: &Path,
    raw_files: &[ParsedFireFile],
    report_errors: bool,
) -> Vec<PathBuf> {
    let mut directories = Vec::new();
    for project in raw_files.iter().flat_map(|parsed| &parsed.raw.projects) {
        let trimmed = project.trim();
        let Some(relative) = normalize_relative_include_path(trimmed) else {
            if report_errors {
                eprintln!("[fire] Invalid projects path '{trimmed}'. Skipping.");
            }
            continue;
        };
        let path = base_dir.join(relative);
        if path.is_dir() && !directories.contains(&path) {
            directories.push(path);
        }
    }
    directories
}

fn parse_raw_files(paths: &[PathBuf], report_errors: bool) -> Vec<ParsedFireFile> {
    let mut parsed = Vec::new();
    for path in paths {
        let Ok(text) = fs::read_to_string(path) else {
            if report_errors {
                eprintln!("[fire] Could not read {}. Skipping.", path.display());
            }
            continue;
        };

        let mut value: yaml_serde::Value = match yaml_serde::from_str(&text) {
            Ok(v) => v,
            Err(err) => {
                if report_errors {
                    eprintln!(
                        "[fire] Invalid YAML in {}: {}. Skipping.",
                        path.display(),
                        err
                    );
                }
                continue;
            }
        };

        if let Err(e) = value.apply_merge() {
            if report_errors {
                eprintln!(
                    "[fire] Merge failed in {}: {}. Skipping.",
                    path.display(),
                    e
                );
            }
            continue;
        }

        let value: FireFileRaw = match yaml_serde::from_value(value) {
            Ok(value) => value,
            Err(err) => {
                if report_errors {
                    eprintln!(
                        "[fire] Invalid config structure in {}: {}. Skipping.",
                        path.display(),
                        err
                    );
                }
                continue;
            }
        };
        parsed.push(ParsedFireFile {
            path: path.clone(),
            raw: value,
        });
    }
    parsed
}

fn to_file_configs(
    raw_files: &[ParsedFireFile],
    source: SourceKind,
    project_dir: &Path,
    default_namespace_prefix: Option<&str>,
    forced_namespace: Option<&NamespaceScope>,
) -> Vec<FileConfig> {
    raw_files
        .iter()
        .map(|parsed| {
            let defaults = parsed.raw.command_defaults();
            FileConfig {
                source,
                project_dir: project_dir.to_path_buf(),
                config_path: parsed.path.clone(),
                scope: scope_from_raw(
                    &parsed.raw,
                    default_namespace_prefix,
                    forced_namespace,
                    infer_group_from_filename(&parsed.path).as_deref(),
                ),
                runtimes: parsed.raw.runtimes.clone(),
                commands: apply_file_defaults_to_commands(&parsed.raw.commands, &defaults),
            }
        })
        .collect()
}

fn apply_file_defaults_to_commands(
    commands: &BTreeMap<String, CommandEntry>,
    defaults: &CommandSpec,
) -> BTreeMap<String, CommandEntry> {
    if command_defaults_empty(defaults) {
        return commands.clone();
    }

    commands
        .iter()
        .map(|(name, entry)| {
            (
                name.clone(),
                apply_file_defaults_to_entry(entry.clone(), defaults),
            )
        })
        .collect()
}

fn apply_file_defaults_to_entry(entry: CommandEntry, defaults: &CommandSpec) -> CommandEntry {
    match entry {
        CommandEntry::Shorthand(exec) => {
            let mut spec = defaults.clone();
            spec.exec = Some(CommandAction::Single(exec));
            CommandEntry::Spec(spec)
        }
        CommandEntry::Spec(mut spec) => {
            if spec.before.trim().is_empty() {
                spec.before = defaults.before.clone();
            }
            if spec.placeholder.trim().is_empty() {
                spec.placeholder = defaults.placeholder.clone();
            }
            if spec.on_unused_args.trim().is_empty() {
                spec.on_unused_args = defaults.on_unused_args.clone();
            }
            match (&defaults.dir, &spec.dir) {
                (DirSetting::Unset, _) => {}
                (DirSetting::Null, DirSetting::Unset) => {
                    spec.dir = DirSetting::Null;
                }
                (DirSetting::Path(default_dir), DirSetting::Unset) => {
                    if !default_dir.trim().is_empty() {
                        spec.dir = defaults.dir.clone();
                    }
                }
                (DirSetting::Path(default_dir), DirSetting::Path(spec_dir))
                    if !default_dir.trim().is_empty()
                        && !spec_dir.trim().is_empty()
                        && !Path::new(spec_dir.trim()).is_absolute() =>
                {
                    spec.dir = DirSetting::Path(join_dir_fragments(default_dir, spec_dir));
                }
                _ => {}
            }
            if spec.check.trim().is_empty() {
                spec.check = defaults.check.clone();
            }
            if spec.runner.is_empty() {
                spec.runner = defaults.runner.clone();
            }
            if spec.fallback_runner.is_empty() {
                spec.fallback_runner = defaults.fallback_runner.clone();
            }
            if spec.shell.trim().is_empty() {
                spec.shell = defaults.shell.clone();
            }
            if matches!(spec.env_file, EnvFileSetting::Unset) {
                spec.env_file = defaults.env_file.clone();
            }
            if spec.environment.is_none() {
                spec.environment = defaults.environment.clone();
            }
            if spec.session.is_none() {
                spec.session = defaults.session;
            }
            if spec.long_running.is_none() {
                spec.long_running = defaults.long_running;
            }

            if !defaults.compute.is_empty() {
                let mut merged = defaults.compute.clone();
                merged.extend(spec.compute.clone());
                spec.compute = merged;
            }
            if !defaults.macros.is_empty() {
                let mut merged = defaults.macros.clone();
                merged.extend(spec.macros.clone());
                spec.macros = merged;
            }

            CommandEntry::Spec(spec)
        }
    }
}

fn join_dir_fragments(base: &str, child: &str) -> String {
    let base = base.trim();
    let child = child.trim();
    if base.is_empty() {
        return child.to_string();
    }
    Path::new(base).join(child).to_string_lossy().to_string()
}

fn command_defaults_empty(defaults: &CommandSpec) -> bool {
    defaults.before.trim().is_empty()
        && defaults.placeholder.trim().is_empty()
        && defaults.on_unused_args.trim().is_empty()
        && defaults.compute.is_empty()
        && defaults.macros.is_empty()
        && defaults.dir.is_effectively_empty()
        && defaults.check.trim().is_empty()
        && defaults.runner.is_empty()
        && defaults.fallback_runner.is_empty()
        && defaults.shell.trim().is_empty()
        && matches!(defaults.env_file, EnvFileSetting::Unset)
        && defaults.environment.is_none()
        && defaults.session.is_none()
        && defaults.long_running.is_none()
}

fn infer_group_from_filename(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let stem = name
        .strip_suffix(".fire.yml")
        .or_else(|| name.strip_suffix(".fire.yaml"))?;
    let trimmed = stem.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn scope_from_raw(
    raw: &FireFileRaw,
    default_namespace_prefix: Option<&str>,
    forced_namespace: Option<&NamespaceScope>,
    inferred_group: Option<&str>,
) -> FileScope {
    // A file without commands never creates a group, explicit or inferred.
    let group = match &raw.group {
        _ if raw.commands.is_empty() => "",
        GroupSetting::Value(value) => value.trim(),
        GroupSetting::Null => "",
        GroupSetting::Unset => inferred_group.unwrap_or("").trim(),
    };
    let group_description = raw.description.trim();
    let (namespace_prefix, namespace_description) = if let Some(namespace) = forced_namespace {
        (namespace.prefix.as_str(), namespace.description.clone())
    } else {
        let prefix = raw
            .namespace
            .as_ref()
            .map(|namespace| namespace.prefix.trim())
            .filter(|value| !value.is_empty())
            .or(default_namespace_prefix)
            .unwrap_or("");
        let description = raw
            .namespace
            .as_ref()
            .map(|namespace| namespace.description.trim())
            .unwrap_or("")
            .to_string();
        (prefix, description)
    };

    match (namespace_prefix.is_empty(), group.is_empty()) {
        (true, true) => FileScope::Root,
        (false, true) => FileScope::Namespace {
            namespace: namespace_prefix.to_string(),
            namespace_description,
        },
        (true, false) => FileScope::Group {
            group: group.to_string(),
            group_description: group_description.to_string(),
        },
        (false, false) => FileScope::NamespaceGroup {
            namespace: namespace_prefix.to_string(),
            namespace_description,
            group: group.to_string(),
            group_description: group_description.to_string(),
        },
    }
}

fn select_directory_default_namespace_prefix(raw_files: &[ParsedFireFile]) -> Option<String> {
    select_directory_explicit_namespace(raw_files).map(|namespace| namespace.prefix)
}

fn select_directory_explicit_namespace(raw_files: &[ParsedFireFile]) -> Option<NamespaceScope> {
    for parsed in raw_files {
        let raw = &parsed.raw;
        if let Some(namespace) = &raw.namespace {
            let prefix = namespace.prefix.trim();
            if !prefix.is_empty() {
                return Some(NamespaceScope {
                    prefix: prefix.to_string(),
                    description: namespace.description.trim().to_string(),
                });
            }
        }
    }
    None
}

fn select_local_default_namespace_prefix(raw_files: &[ParsedFireFile], cwd: &Path) -> String {
    if let Some(prefix) = select_directory_default_namespace_prefix(raw_files) {
        return prefix;
    }

    let raw = cwd
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("default");
    let normalized = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                ch.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>();
    let trimmed = normalized.trim_matches('-');
    if trimmed.is_empty() {
        "default".to_string()
    } else {
        trimmed.to_string()
    }
}

fn discover_config_files(base_dir: impl AsRef<Path>) -> Vec<PathBuf> {
    let mut base_files = Vec::new();
    let mut pattern_files = Vec::new();

    let Ok(entries) = fs::read_dir(base_dir) else {
        return Vec::new();
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }

        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };

        if matches!(name, "fire.yml" | "fire.yaml") {
            base_files.push(path);
            continue;
        }

        if name.ends_with(".fire.yml") || name.ends_with(".fire.yaml") {
            pattern_files.push(path);
        }
    }

    base_files.sort();
    pattern_files.sort();
    base_files.extend(pattern_files);
    base_files
}

fn discover_config_files_from_dirs(directories: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = BTreeSet::new();
    for directory in directories {
        for path in discover_config_files(directory) {
            files.insert(path);
        }
    }
    files.into_iter().collect()
}

fn resolve_include_directories(
    base_dir: &Path,
    raw_files: &[ParsedFireFile],
    report_errors: bool,
) -> Vec<PathBuf> {
    let mut directories = BTreeSet::new();

    for parsed in raw_files {
        let raw = &parsed.raw;
        for include in &raw.include {
            let trimmed = include.trim();
            if trimmed.is_empty() {
                continue;
            }

            let Some(relative) = normalize_relative_include_path(trimmed) else {
                if report_errors {
                    eprintln!("[fire] Invalid include path '{trimmed}'. Skipping.");
                }
                continue;
            };

            let path = base_dir.join(relative);
            if !path.is_dir() {
                if report_errors {
                    eprintln!(
                        "[fire] Include directory '{}' does not exist. Skipping.",
                        path.display()
                    );
                }
                continue;
            }

            directories.insert(path);
        }
    }

    directories.into_iter().collect()
}

fn normalize_relative_include_path(path: &str) -> Option<PathBuf> {
    let raw = Path::new(path);
    if raw.is_absolute() {
        return None;
    }

    let mut normalized = PathBuf::new();
    for component in raw.components() {
        match component {
            Component::Normal(segment) => normalized.push(segment),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }

    if normalized.as_os_str().is_empty() {
        return None;
    }

    Some(normalized)
}

#[cfg(test)]
mod tests {
    fn one_command() -> BTreeMap<String, CommandEntry> {
        BTreeMap::from([(
            "run".to_string(),
            CommandEntry::Shorthand("echo run".to_string()),
        )])
    }

    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("fire-{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn missing_namespace_uses_directory_explicit_prefix() {
        let raw = FireFileRaw::default();
        let scope = scope_from_raw(&raw, Some("ex"), None, None);
        match scope {
            FileScope::Namespace { namespace, .. } => assert_eq!(namespace, "ex"),
            _ => panic!("expected namespace scope"),
        }
    }

    #[test]
    fn missing_namespace_without_directory_prefix_stays_root() {
        let raw = FireFileRaw::default();
        let scope = scope_from_raw(&raw, None, None, None);
        match scope {
            FileScope::Root => {}
            _ => panic!("expected root scope"),
        }
    }

    #[test]
    fn select_directory_default_namespace_prefix_reads_first_explicit() {
        let files = vec![
            ParsedFireFile {
                path: PathBuf::from("/tmp/one.fire.yml"),
                raw: FireFileRaw {
                    group: GroupSetting::Unset,
                    namespace: Some(NamespaceRaw {
                        prefix: "ex".to_string(),
                        description: String::new(),
                    }),
                    include: Vec::new(),
                    runtimes: BTreeMap::new(),
                    commands: BTreeMap::new(),
                    _extra: BTreeMap::new(),
                    ..FireFileRaw::default()
                },
            },
            ParsedFireFile {
                path: PathBuf::from("/tmp/two.fire.yml"),
                raw: FireFileRaw {
                    group: GroupSetting::Unset,
                    namespace: None,
                    include: Vec::new(),
                    runtimes: BTreeMap::new(),
                    commands: BTreeMap::new(),
                    _extra: BTreeMap::new(),
                    ..FireFileRaw::default()
                },
            },
        ];
        let selected = select_directory_default_namespace_prefix(&files);
        assert_eq!(selected, Some("ex".to_string()));
    }

    #[test]
    fn select_local_default_namespace_prefix_falls_back_to_directory_name() {
        let files = vec![ParsedFireFile {
            path: PathBuf::from("/tmp/one.fire.yml"),
            raw: FireFileRaw::default(),
        }];
        let cwd = PathBuf::from("/tmp/My Project");
        let selected = select_local_default_namespace_prefix(&files, &cwd);
        assert_eq!(selected, "my-project".to_string());
    }

    #[test]
    fn included_file_uses_forced_root_namespace() {
        let raw = FireFileRaw {
            group: GroupSetting::Value("backend".to_string()),
            description: "Backend commands".to_string(),
            namespace: Some(NamespaceRaw {
                prefix: "custom".to_string(),
                description: "Custom".to_string(),
            }),
            include: Vec::new(),
            runtimes: BTreeMap::new(),
            commands: one_command(),
            _extra: BTreeMap::new(),
            ..FireFileRaw::default()
        };
        let forced = NamespaceScope {
            prefix: "ex".to_string(),
            description: "Example".to_string(),
        };

        let scope = scope_from_raw(&raw, None, Some(&forced), None);
        match scope {
            FileScope::NamespaceGroup {
                namespace,
                namespace_description,
                group,
                group_description,
            } => {
                assert_eq!(namespace, "ex");
                assert_eq!(namespace_description, "Example");
                assert_eq!(group, "backend");
                assert_eq!(group_description, "Backend commands");
            }
            _ => panic!("expected namespace group scope"),
        }
    }

    #[test]
    fn file_level_description_applies_to_group_scope() {
        let raw = FireFileRaw {
            group: GroupSetting::Value("backend".to_string()),
            description: "Backend commands".to_string(),
            commands: one_command(),
            ..FireFileRaw::default()
        };

        let scope = scope_from_raw(&raw, None, None, None);
        match scope {
            FileScope::Group {
                group,
                group_description,
            } => {
                assert_eq!(group, "backend");
                assert_eq!(group_description, "Backend commands");
            }
            _ => panic!("expected group scope"),
        }
    }

    #[test]
    fn omitted_group_is_inferred_from_filename() {
        let raw = FireFileRaw {
            commands: one_command(),
            ..FireFileRaw::default()
        };
        let scope = scope_from_raw(&raw, None, None, Some("tracking"));
        match scope {
            FileScope::Group { group, .. } => assert_eq!(group, "tracking"),
            _ => panic!("expected group scope"),
        }
    }

    #[test]
    fn file_without_commands_does_not_infer_group() {
        let raw = FireFileRaw::default();
        let scope = scope_from_raw(&raw, None, None, Some("tracking"));
        assert!(matches!(scope, FileScope::Root), "got {scope:?}");
    }

    #[test]
    fn file_without_commands_ignores_explicit_group() {
        let raw = FireFileRaw {
            group: GroupSetting::Value("backend".to_string()),
            ..FireFileRaw::default()
        };
        let forced = NamespaceScope {
            prefix: "ex".to_string(),
            description: "Example".to_string(),
        };
        let scope = scope_from_raw(&raw, None, Some(&forced), Some("tracking"));
        assert!(
            matches!(&scope, FileScope::Namespace { namespace, .. } if namespace == "ex"),
            "got {scope:?}"
        );
    }

    #[test]
    fn null_group_stays_ungrouped() {
        let raw = FireFileRaw {
            group: GroupSetting::Null,
            commands: one_command(),
            ..FireFileRaw::default()
        };
        let scope = scope_from_raw(&raw, None, None, Some("tracking"));
        match scope {
            FileScope::Root => {}
            _ => panic!("expected root scope"),
        }
    }

    #[test]
    fn explicit_group_overrides_inferred() {
        let raw = FireFileRaw {
            group: GroupSetting::Value("backend".to_string()),
            commands: one_command(),
            ..FireFileRaw::default()
        };
        let scope = scope_from_raw(&raw, None, None, Some("tracking"));
        match scope {
            FileScope::Group { group, .. } => assert_eq!(group, "backend"),
            _ => panic!("expected group scope"),
        }
    }

    #[test]
    fn base_fire_file_does_not_infer_group() {
        assert_eq!(infer_group_from_filename(Path::new("/tmp/fire.yml")), None);
        assert_eq!(infer_group_from_filename(Path::new("/tmp/fire.yaml")), None);
    }

    #[test]
    fn infer_group_from_filename_uses_verbatim_stem() {
        assert_eq!(
            infer_group_from_filename(Path::new("/tmp/tracking.fire.yml")),
            Some("tracking".to_string())
        );
        assert_eq!(
            infer_group_from_filename(Path::new("/tmp/instance.fire.yaml")),
            Some("instance".to_string())
        );
        assert_eq!(
            infer_group_from_filename(Path::new("/tmp/config.sample.fire.yml")),
            Some("config.sample".to_string())
        );
    }

    #[test]
    fn group_yaml_deserialization_states() {
        let unset: FireFileRaw = yaml_serde::from_str("commands: {}").expect("deserialize");
        assert_eq!(unset.group, GroupSetting::Unset);

        let null: FireFileRaw =
            yaml_serde::from_str("group: null\ncommands: {}").expect("deserialize");
        assert_eq!(null.group, GroupSetting::Null);

        let value: FireFileRaw =
            yaml_serde::from_str("group: backend\ncommands: {}").expect("deserialize");
        assert_eq!(value.group, GroupSetting::Value("backend".to_string()));
    }

    #[test]
    fn namespace_string_is_prefix_shorthand() {
        let short: FireFileRaw =
            yaml_serde::from_str("namespace: tools\ncommands: {}").expect("deserialize");
        let ns = short.namespace.expect("namespace");
        assert_eq!(ns.prefix, "tools");
        assert_eq!(ns.description, "");

        let long: FireFileRaw =
            yaml_serde::from_str("namespace:\n  prefix: tools\n  description: Tools\ncommands: {}")
                .expect("deserialize");
        let ns = long.namespace.expect("namespace");
        assert_eq!(ns.prefix, "tools");
        assert_eq!(ns.description, "Tools");
    }

    #[test]
    fn to_file_configs_infers_group_from_filename() {
        let parsed = vec![ParsedFireFile {
            path: PathBuf::from("/tmp/project/tracking.fire.yml"),
            raw: FireFileRaw {
                commands: one_command(),
                ..FireFileRaw::default()
            },
        }];
        let files = to_file_configs(
            &parsed,
            SourceKind::Local,
            Path::new("/tmp/project"),
            None,
            None,
        );
        match &files[0].scope {
            FileScope::Group { group, .. } => assert_eq!(group, "tracking"),
            _ => panic!("expected group scope"),
        }
    }

    #[test]
    fn include_paths_must_be_relative_and_non_parent() {
        assert!(normalize_relative_include_path("samples/").is_some());
        assert!(normalize_relative_include_path("./samples").is_some());
        assert!(normalize_relative_include_path("../samples").is_none());
        assert!(normalize_relative_include_path("/abs").is_none());
        assert!(normalize_relative_include_path("").is_none());
    }

    #[test]
    fn local_load_includes_directories_without_recursion_and_inherits_namespace() {
        let root = unique_temp_dir("local-include");
        let samples_dir = root.join("samples");
        let nested_dir = samples_dir.join("nested");
        fs::create_dir_all(&nested_dir).expect("create include dirs");

        fs::write(
            root.join("fire.yml"),
            r#"
namespace:
  prefix: ex
  description: Example
include:
  - samples/
commands:
  run:
    exec: npm run
"#,
        )
        .expect("write root file");

        fs::write(
            samples_dir.join("deploy.fire.yml"),
            r#"
group: backend
namespace:
  prefix: ignored
  description: Ignored
commands:
  build:
    exec: npm run build
"#,
        )
        .expect("write included file");

        fs::write(
            nested_dir.join("ignored.fire.yml"),
            r#"
commands:
  deep:
    exec: echo deep
"#,
        )
        .expect("write nested file");

        let files = load_local_file_configs(&root, SourceKind::Local);
        let has_build = files.iter().any(|file| file.commands.contains_key("build"));
        let has_deep = files.iter().any(|file| file.commands.contains_key("deep"));
        assert!(has_build);
        assert!(!has_deep);

        let backend_scope = files
            .iter()
            .find(|file| file.commands.contains_key("build"))
            .map(|file| file.scope.clone())
            .expect("backend scope");

        match backend_scope {
            FileScope::NamespaceGroup {
                namespace,
                namespace_description,
                group,
                group_description: _,
            } => {
                assert_eq!(namespace, "ex");
                assert_eq!(namespace_description, "Example");
                assert_eq!(group, "backend");
            }
            _ => panic!("expected namespace group"),
        }

        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn global_load_includes_directories_without_extra_install_step() {
        let root = unique_temp_dir("global-include");
        let samples_dir = root.join("samples");
        fs::create_dir_all(&samples_dir).expect("create include dirs");

        fs::write(
            root.join("fire.yml"),
            r#"
include:
  - samples/
commands:
  root:
    exec: echo root
"#,
        )
        .expect("write root file");

        fs::write(
            samples_dir.join("test.fire.yml"),
            r#"
commands:
  test:
    exec: echo test
"#,
        )
        .expect("write included file");

        let files = load_global_file_configs(&root, SourceKind::Global);
        let has_root = files.iter().any(|file| file.commands.contains_key("root"));
        let has_test = files.iter().any(|file| file.commands.contains_key("test"));

        assert!(has_root);
        assert!(has_test);

        fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn eval_only_command_is_runnable() {
        let command = CommandEntry::Spec(CommandSpec {
            eval: Some(CommandAction::Single("py:sayHello()".to_string())),
            ..CommandSpec::default()
        });
        assert!(command.is_runnable());
    }

    #[test]
    fn command_without_exec_run_or_eval_is_not_runnable() {
        let command = CommandEntry::Spec(CommandSpec::default());
        assert!(!command.is_runnable());
    }

    #[test]
    fn yaml_anchors_merge_keys_work() {
        let yaml = r#"
x-common: &common
  description: Shared description

commands:
  param:
    <<: *common
    exec: echo hi
"#;
        let mut value: yaml_serde::Value = yaml_serde::from_str(yaml).expect("parse yaml");
        // Apply merge keys manually as we do in production code
        value.apply_merge().expect("merge");
        let raw: FireFileRaw = yaml_serde::from_value(value).expect("deserialize");

        let command = raw.commands.get("param").expect("param command");
        match command {
            CommandEntry::Spec(spec) => {
                assert_eq!(spec.description, "Shared description");
            }
            _ => panic!("expected spec"),
        }
    }

    #[test]
    fn file_level_dir_applies_to_top_level_commands() {
        let raw = FireFileRaw {
            dir: DirSetting::Path("./schemas".to_string()),
            commands: BTreeMap::from([(
                "hello".to_string(),
                CommandEntry::Shorthand("echo hi".to_string()),
            )]),
            ..FireFileRaw::default()
        };

        let parsed = vec![ParsedFireFile {
            path: PathBuf::from("/tmp/project/fire.yml"),
            raw,
        }];
        let files = to_file_configs(
            &parsed,
            SourceKind::Local,
            Path::new("/tmp/project"),
            None,
            None,
        );
        let command = files[0].commands.get("hello").expect("hello command");
        let spec = command.spec().expect("spec command");
        assert_eq!(spec.dir, DirSetting::Path("./schemas".to_string()));
    }

    #[test]
    fn yaml_null_dir_is_supported_at_file_and_command_level() {
        let yaml = r#"
dir: null

commands:
  inherited: echo hi
  explicit:
    dir: null
    exec: echo hi
"#;
        let raw: FireFileRaw = yaml_serde::from_str(yaml).expect("deserialize");
        assert_eq!(raw.dir, DirSetting::Null);

        let parsed = vec![ParsedFireFile {
            path: PathBuf::from("/tmp/project/fire.yml"),
            raw,
        }];
        let files = to_file_configs(
            &parsed,
            SourceKind::Local,
            Path::new("/tmp/project"),
            None,
            None,
        );

        let inherited = files[0]
            .commands
            .get("inherited")
            .expect("inherited command");
        assert_eq!(inherited.spec().expect("spec").dir, DirSetting::Null);

        let explicit = files[0].commands.get("explicit").expect("explicit command");
        assert_eq!(explicit.spec().expect("spec").dir, DirSetting::Null);
    }

    #[test]
    fn command_level_dir_overrides_file_level_dir() {
        let raw = FireFileRaw {
            dir: DirSetting::Path("./schemas".to_string()),
            commands: BTreeMap::from([(
                "hello".to_string(),
                CommandEntry::Spec(CommandSpec {
                    dir: DirSetting::Path("custom".to_string()),
                    exec: Some(CommandAction::Single("echo hi".to_string())),
                    ..CommandSpec::default()
                }),
            )]),
            ..FireFileRaw::default()
        };

        let parsed = vec![ParsedFireFile {
            path: PathBuf::from("/tmp/project/fire.yml"),
            raw,
        }];
        let files = to_file_configs(
            &parsed,
            SourceKind::Local,
            Path::new("/tmp/project"),
            None,
            None,
        );
        let command = files[0].commands.get("hello").expect("hello command");
        let spec = command.spec().expect("spec command");
        assert_eq!(spec.dir, DirSetting::Path("./schemas/custom".to_string()));
    }

    #[test]
    fn absolute_command_dir_does_not_chain_with_file_level_dir() {
        let raw = FireFileRaw {
            dir: DirSetting::Path("./schemas".to_string()),
            commands: BTreeMap::from([(
                "hello".to_string(),
                CommandEntry::Spec(CommandSpec {
                    dir: DirSetting::Path("/tmp/absolute".to_string()),
                    exec: Some(CommandAction::Single("echo hi".to_string())),
                    ..CommandSpec::default()
                }),
            )]),
            ..FireFileRaw::default()
        };

        let parsed = vec![ParsedFireFile {
            path: PathBuf::from("/tmp/project/fire.yml"),
            raw,
        }];
        let files = to_file_configs(
            &parsed,
            SourceKind::Local,
            Path::new("/tmp/project"),
            None,
            None,
        );
        let command = files[0].commands.get("hello").expect("hello command");
        let spec = command.spec().expect("spec command");
        assert_eq!(spec.dir, DirSetting::Path("/tmp/absolute".to_string()));
    }

    #[test]
    fn local_implicit_namespace_requires_single_value() {
        let config_single = LoadedConfig {
            merged_namespaces: Default::default(),
            files: vec![FileConfig {
                source: SourceKind::Local,
                project_dir: PathBuf::from("."),
                config_path: PathBuf::from("/tmp/fire-test.yml"),
                scope: FileScope::Namespace {
                    namespace: "ex".to_string(),
                    namespace_description: String::new(),
                },
                runtimes: BTreeMap::new(),
                commands: BTreeMap::new(),
            }],
        };
        assert_eq!(
            local_implicit_namespace(&config_single),
            Some("ex".to_string())
        );

        let config_multiple = LoadedConfig {
            merged_namespaces: Default::default(),
            files: vec![
                FileConfig {
                    source: SourceKind::Local,
                    project_dir: PathBuf::from("."),
                    config_path: PathBuf::from("/tmp/fire-test.yml"),
                    scope: FileScope::Namespace {
                        namespace: "ex".to_string(),
                        namespace_description: String::new(),
                    },
                    runtimes: BTreeMap::new(),
                    commands: BTreeMap::new(),
                },
                FileConfig {
                    source: SourceKind::Local,
                    project_dir: PathBuf::from("."),
                    config_path: PathBuf::from("/tmp/fire-test.yml"),
                    scope: FileScope::Namespace {
                        namespace: "qa".to_string(),
                        namespace_description: String::new(),
                    },
                    runtimes: BTreeMap::new(),
                    commands: BTreeMap::new(),
                },
            ],
        };
        assert_eq!(local_implicit_namespace(&config_multiple), None);
    }
}
