use crate::config::LocalPostgresConfig;
use anyhow::{Context, Result, anyhow, bail};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};
use url::Url;

pub fn reset_db(local: &LocalPostgresConfig, assume_yes: bool, database_url: &str) -> Result<()> {
    delete_db(local, assume_yes)?;
    start_db(local, database_url)?;
    Ok(())
}

pub fn status_db(local: &LocalPostgresConfig, database_url: &str) -> Result<()> {
    let initialized = is_cluster_initialized(local);
    let running = if initialized {
        is_db_running(local)?
    } else {
        false
    };
    let db_exists = if running {
        Some(database_exists(local, database_url)?)
    } else {
        None
    };
    let healthy = if running {
        Some(database_connection_healthy(local, database_url)?)
    } else {
        None
    };

    println!("initialized: {}", yes_no(initialized));
    println!("running: {}", yes_no(running));
    match db_exists {
        Some(value) => println!("database_exists: {}", yes_no(value)),
        None => println!("database_exists: unknown (postgres not running)"),
    }
    match healthy {
        Some(value) => println!("connection_healthy: {}", yes_no(value)),
        None => println!("connection_healthy: unknown (postgres not running)"),
    }
    Ok(())
}

fn init_db(local: &LocalPostgresConfig, database_url: &str) -> Result<()> {
    let connection = LocalDbConnection::from_url(database_url)?;
    ensure_postgres_data_dir_permissions(local)?;
    run_command(
        Command::new("initdb")
            .arg("-D")
            .arg(&local.data_dir)
            .arg("--username")
            .arg(&connection.user)
            .arg("--auth=trust"),
        "initdb",
    )?;
    fs::create_dir_all(&local.socket_dir)
        .with_context(|| format!("failed to create socket dir {}", local.socket_dir))?;
    ensure_pg_hba_rule(local)?;
    Ok(())
}

fn start_postgres(local: &LocalPostgresConfig, database_url: &str) -> Result<()> {
    let connection = LocalDbConnection::from_url(database_url)?;
    ensure_parent_dir(&local.log_file)?;
    let socket_dir = ensure_absolute_dir(&local.socket_dir)?;
    let mut startup_options = format!(
        "-k {} -p {} -c max_connections={} -c listen_addresses={} -c shared_buffers={} -c effective_cache_size={} -c work_mem={} -c checkpoint_timeout={} -c max_wal_size={} -c wal_compression={} -c synchronous_commit={}",
        shell_word(&socket_dir.to_string_lossy()),
        connection.port,
        local.max_connections,
        shell_word(&local.listen_addresses),
        shell_word(&local.shared_buffers),
        shell_word(&local.effective_cache_size),
        shell_word(&local.work_mem),
        shell_word(&local.checkpoint_timeout),
        shell_word(&local.max_wal_size),
        if local.wal_compression { "on" } else { "off" },
        if local.synchronous_commit {
            "on"
        } else {
            "off"
        },
    );
    startup_options.push_str(" -c shared_preload_libraries=pg_stat_statements");
    // The queue tables carry per-table dead-row thresholds; check them every 15 s
    // instead of once a minute.
    startup_options.push_str(" -c autovacuum_naptime=15s");
    // Force a canonical timezone name to avoid startup/session failures on hosts
    // where "UTC" alias resolution is incomplete but "Etc/UTC" is available.
    startup_options.push_str(" -c timezone=Etc/UTC");
    run_command(
        Command::new("pg_ctl")
            .arg("-D")
            .arg(&local.data_dir)
            .arg("-l")
            .arg(&local.log_file)
            .arg("-o")
            .arg(startup_options)
            .arg("start"),
        "pg_ctl start",
    )
}

fn ensure_database(local: &LocalPostgresConfig, database_url: &str) -> Result<()> {
    let connection = LocalDbConnection::from_url(database_url)?;
    if !database_exists(local, database_url)? {
        let socket_dir = ensure_absolute_dir(&local.socket_dir)?;
        eprintln!("creating database '{}'", connection.database);
        run_command(
            Command::new("createdb")
                .arg("-h")
                .arg(&socket_dir)
                .arg("-p")
                .arg(connection.port.to_string())
                .arg("-U")
                .arg(&connection.user)
                .arg(&connection.database),
            "createdb",
        )?;
    } else {
        eprintln!("database '{}' already exists", connection.database);
    }
    Ok(())
}

fn ensure_database_and_migrations(local: &LocalPostgresConfig, database_url: &str) -> Result<()> {
    ensure_database(local, database_url)?;
    let connection = LocalDbConnection::from_url(database_url)?;
    eprintln!("applying migrations");
    let migrations_dir = resolve_migrations_dir();
    run_command(
        Command::new("sqlx")
            .arg("migrate")
            .arg("run")
            .arg("--source")
            .arg(&migrations_dir)
            .arg("--database-url")
            .arg(database_url),
        "sqlx migrate run",
    )?;

    eprintln!("enabling pg_stat_statements extension");
    let socket_dir = ensure_absolute_dir(&local.socket_dir)?;
    run_command(
        Command::new("psql")
            .arg("-h")
            .arg(&socket_dir)
            .arg("-p")
            .arg(connection.port.to_string())
            .arg("-U")
            .arg(&connection.user)
            .arg("-d")
            .arg(&connection.database)
            .arg("-c")
            .arg("CREATE EXTENSION IF NOT EXISTS pg_stat_statements;"),
        "psql create extension pg_stat_statements",
    )?;

    Ok(())
}

pub fn resolve_migrations_dir() -> String {
    if let Ok(path) = std::env::var("GAMMABOARD_MIGRATIONS_DIR")
        && !path.trim().is_empty()
    {
        return path;
    }
    let embedded = "/usr/local/share/gammaboard/migrations";
    if Path::new(embedded).exists() {
        return embedded.to_string();
    }
    "migrations".to_string()
}

pub fn start_db(local: &LocalPostgresConfig, database_url: &str) -> Result<()> {
    require_commands(&["initdb", "pg_ctl", "createdb", "psql", "sqlx"])?;
    start_postgres_cluster(local, database_url)?;
    ensure_database_and_migrations(local, database_url)
}

pub fn start_postgres_cluster(local: &LocalPostgresConfig, database_url: &str) -> Result<()> {
    require_commands(&["initdb", "pg_ctl"])?;
    ensure_postgres_data_dir_permissions(local)?;
    if !is_cluster_initialized(local) {
        eprintln!("postgres cluster not initialized; creating new cluster");
        init_db(local, database_url)?;
    } else {
        eprintln!("postgres cluster already initialized");
    }
    ensure_pg_hba_rule(local)?;

    if !is_db_running(local)? {
        eprintln!("postgres is stopped; starting");
        start_postgres(local, database_url)?;
    } else {
        eprintln!("postgres already running");
    }

    Ok(())
}

pub fn require_commands(commands: &[&str]) -> Result<()> {
    let missing: Vec<_> = commands
        .iter()
        .copied()
        .filter(|command| !command_in_path(command))
        .collect();
    if !missing.is_empty() {
        let hint = if missing.iter().any(|name| {
            matches!(
                *name,
                "initdb" | "pg_ctl" | "pg_dump" | "pg_restore" | "psql" | "createdb"
            )
        }) {
            "Install PostgreSQL server/client tools and add their bin directory to PATH."
        } else {
            "Install the required tools and add their executable directory to PATH."
        };
        bail!(
            "Missing dependencies (executables not found on PATH): {}. {hint}",
            missing.join(", ")
        );
    }
    Ok(())
}

fn command_in_path(command: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| {
        std::env::split_paths(&paths).any(|directory| {
            fs::metadata(directory.join(command)).is_ok_and(|metadata| {
                if !metadata.is_file() {
                    return false;
                }
                #[cfg(unix)]
                {
                    metadata.permissions().mode() & 0o111 != 0
                }
                #[cfg(not(unix))]
                {
                    true
                }
            })
        })
    })
}

/// How long `pg_ctl stop` waits for the shutdown checkpoint to finish.
pub const POSTGRES_STOP_TIMEOUT_SECS: u64 = 600;

pub fn stop_db(local: &LocalPostgresConfig) -> Result<()> {
    if !Path::new(&local.data_dir).exists() {
        eprintln!("postgres already stopped (data directory missing)");
        return Ok(());
    }
    if !is_db_running(local)? {
        eprintln!("postgres already stopped");
        return Ok(());
    }
    eprintln!("stopping postgres");
    // A fast shutdown still writes every dirty buffer. With large shared_buffers
    // on a busy disk that exceeds pg_ctl's default 60 s wait, and interrupting it
    // would only force crash recovery on the next start.
    let status = Command::new("pg_ctl")
        .arg("-D")
        .arg(&local.data_dir)
        .arg("stop")
        .arg("--timeout")
        .arg(POSTGRES_STOP_TIMEOUT_SECS.to_string())
        .stdout(Stdio::from(std::io::stderr()))
        .status()
        .context("failed to spawn pg_ctl stop")?;
    if status.success() {
        Ok(())
    } else {
        eprintln!("pg_ctl stop exited with status {status}; ignoring");
        Ok(())
    }
}

pub fn delete_db(local: &LocalPostgresConfig, assume_yes: bool) -> Result<()> {
    confirm(
        assume_yes,
        "db delete",
        &format!(
            "Delete local postgres state? This deletes '{}' and '{}'.",
            local.data_dir, local.socket_dir
        ),
    )?;
    stop_db(local)?;
    let removed_data = remove_path_if_exists(&local.data_dir)?;
    let removed_socket = remove_path_if_exists(&local.socket_dir)?;
    if !removed_data && !removed_socket {
        eprintln!("nothing to delete (no local postgres state found)");
    } else {
        if removed_data {
            eprintln!("deleted {}", local.data_dir);
        }
        if removed_socket {
            eprintln!("deleted {}", local.socket_dir);
        }
    }
    Ok(())
}

fn confirm(assume_yes: bool, command: &str, prompt: &str) -> Result<()> {
    if assume_yes {
        return Ok(());
    }
    if !io::stdin().is_terminal() {
        bail!("{command} requires --yes in non-interactive mode");
    }

    print!("{prompt} [y/N]: ");
    io::stdout().flush().context("failed to flush stdout")?;
    let mut line = String::new();
    io::stdin()
        .read_line(&mut line)
        .context("failed reading confirmation response")?;
    let answer = line.trim().to_ascii_lowercase();
    if answer == "y" || answer == "yes" {
        Ok(())
    } else {
        bail!("aborted {command}");
    }
}

pub fn backup_db(database_url: &str, output: Option<PathBuf>) -> Result<()> {
    require_commands(&["pg_dump"])?;
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock moved backwards")?
        .as_secs();
    let output_path =
        output.unwrap_or_else(|| PathBuf::from(format!("backups/gammaboard-{timestamp}.dump")));
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    run_command(
        Command::new("pg_dump")
            .arg("--format=custom")
            .arg("--file")
            .arg(&output_path)
            .arg(database_url),
        "pg_dump",
    )?;
    println!("{}", output_path.display());
    Ok(())
}

pub fn restore_db(
    local: &LocalPostgresConfig,
    database_url: &str,
    backup: &Path,
    assume_yes: bool,
) -> Result<()> {
    if !backup.is_file() {
        bail!(
            "backup does not exist or is not a file: {}",
            backup.display()
        );
    }
    confirm(
        assume_yes,
        "db restore",
        "Replace the configured database with this backup? Current data will be overwritten.",
    )?;
    require_commands(&["initdb", "pg_ctl", "createdb", "psql", "sqlx", "pg_restore"])?;
    start_postgres_cluster(local, database_url)?;
    ensure_database(local, database_url)?;
    run_command(
        Command::new("psql")
            .arg("--variable=ON_ERROR_STOP=1")
            .arg(database_url)
            .arg("--command")
            .arg("DROP SCHEMA public CASCADE; CREATE SCHEMA public;"),
        "psql reset public schema",
    )?;
    run_command(
        Command::new("pg_restore")
            .arg("--no-owner")
            .arg("--exit-on-error")
            .arg("--dbname")
            .arg(database_url)
            .arg(backup),
        "pg_restore",
    )?;
    ensure_database_and_migrations(local, database_url)?;
    println!("restored {}", backup.display());
    Ok(())
}

fn is_cluster_initialized(local: &LocalPostgresConfig) -> bool {
    Path::new(&local.data_dir).join("PG_VERSION").is_file()
}

pub fn is_db_running(local: &LocalPostgresConfig) -> Result<bool> {
    require_commands(&["pg_ctl"])?;
    let output = Command::new("pg_ctl")
        .arg("-D")
        .arg(&local.data_dir)
        .arg("status")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("failed to spawn pg_ctl status")?;
    Ok(output.success())
}

fn database_exists(local: &LocalPostgresConfig, database_url: &str) -> Result<bool> {
    let connection = LocalDbConnection::from_url(database_url)?;
    let query = format!(
        "SELECT EXISTS(SELECT 1 FROM pg_database WHERE datname = '{}');",
        escape_sql_literal(&connection.database)
    );
    let output = run_psql_query(local, &connection, "template1", &query)?;
    match output.trim() {
        "t" => Ok(true),
        "f" => Ok(false),
        other => bail!("unexpected database_exists query output: {other}"),
    }
}

fn database_connection_healthy(local: &LocalPostgresConfig, database_url: &str) -> Result<bool> {
    let connection = LocalDbConnection::from_url(database_url)?;
    let output = run_psql_query(local, &connection, &connection.database, "SELECT 1;")?;
    Ok(output.trim() == "1")
}

fn run_psql_query(
    local: &LocalPostgresConfig,
    connection: &LocalDbConnection,
    database: &str,
    sql: &str,
) -> Result<String> {
    let socket_dir = ensure_absolute_dir(&local.socket_dir)?;
    let output = Command::new("psql")
        .arg("-h")
        .arg(&socket_dir)
        .arg("-p")
        .arg(connection.port.to_string())
        .arg("-U")
        .arg(&connection.user)
        .arg("-d")
        .arg(database)
        .arg("-t")
        .arg("-A")
        .arg("-c")
        .arg(sql)
        .output()
        .context("failed to spawn psql")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("psql query failed with status {}: {stderr}", output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn escape_sql_literal(value: &str) -> String {
    value.replace('\'', "''")
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

fn run_command(command: &mut Command, label: &str) -> Result<()> {
    let status = command
        .stdout(Stdio::from(std::io::stderr()))
        .status()
        .with_context(|| format!("failed to spawn {label}"))?;
    if status.success() {
        Ok(())
    } else {
        bail!("{label} failed with status {status}")
    }
}

fn ensure_parent_dir(path: &str) -> Result<()> {
    if let Some(parent) = Path::new(path).parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    Ok(())
}

fn ensure_absolute_dir(path: &str) -> Result<PathBuf> {
    fs::create_dir_all(path).with_context(|| format!("failed to create directory {path}"))?;
    std::env::current_dir()
        .context("failed to resolve current working directory")?
        .join(path)
        .canonicalize()
        .with_context(|| format!("failed to resolve absolute path for {path}"))
}

fn ensure_pg_hba_rule(local: &LocalPostgresConfig) -> Result<()> {
    let hba_path = Path::new(&local.data_dir).join("pg_hba.conf");
    if !hba_path.exists() {
        return Ok(());
    }
    let trust_scope = postgres_trust_scope(&local.listen_addresses);
    let rule = format!("host all all {trust_scope} trust");
    let existing = fs::read_to_string(&hba_path)
        .with_context(|| format!("failed to read {}", hba_path.display()))?;
    let managed_rules = [
        "host all all 127.0.0.1/32 trust",
        "host all all 0.0.0.0/0 trust",
        "host all all samenet trust",
    ];
    let mut content = existing
        .lines()
        .filter(|line| !managed_rules.contains(&line.trim()))
        .collect::<Vec<_>>()
        .join("\n");
    if !content.is_empty() {
        content.push('\n');
    }
    content.push_str(&rule);
    content.push('\n');
    fs::write(&hba_path, content)
        .with_context(|| format!("failed to update {}", hba_path.display()))?;
    Ok(())
}

fn postgres_trust_scope(listen_addresses: &str) -> &'static str {
    let mut addresses = listen_addresses.split(',').map(str::trim).peekable();
    let has_addresses = addresses.peek().is_some();
    if has_addresses
        && addresses.all(|address| matches!(address, "localhost" | "127.0.0.1" | "::1"))
    {
        "127.0.0.1/32"
    } else {
        "samenet"
    }
}

fn ensure_postgres_data_dir_permissions(local: &LocalPostgresConfig) -> Result<()> {
    let data_dir = Path::new(&local.data_dir);
    if let Some(parent) = data_dir.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    fs::create_dir_all(data_dir)
        .with_context(|| format!("failed to create {}", data_dir.display()))?;
    #[cfg(unix)]
    {
        fs::set_permissions(data_dir, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("failed to chmod 0700 {}", data_dir.display()))?;
    }
    Ok(())
}

fn remove_path_if_exists(path: &str) -> Result<bool> {
    let path = Path::new(path);
    if !path.exists() {
        return Ok(false);
    }
    if path.is_dir() {
        fs::remove_dir_all(path).with_context(|| format!("failed to remove {}", path.display()))?;
    } else {
        fs::remove_file(path).with_context(|| format!("failed to remove {}", path.display()))?;
    }
    Ok(true)
}

struct LocalDbConnection {
    user: String,
    database: String,
    port: u16,
}

impl LocalDbConnection {
    fn from_url(database_url: &str) -> Result<Self> {
        let url = Url::parse(database_url).with_context(|| {
            format!("failed to parse database.url from cli config: {database_url}")
        })?;
        let user = url.username().trim().to_string();
        if user.is_empty() {
            return Err(anyhow!("database.url must include a username"));
        }
        let database = url
            .path_segments()
            .and_then(|mut segments| segments.next_back())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| anyhow!("database.url must include a database name path"))?
            .to_string();
        let port = url.port().ok_or_else(|| {
            anyhow!("database.url must include an explicit port for local postgres commands")
        })?;
        Ok(Self {
            user,
            database,
            port,
        })
    }
}

/// Instance mode uses bundled migrations, independent of the caller's directory.
pub async fn migrate_instance(database_url: &str) -> Result<()> {
    use sqlx::Connection;
    let mut connection = sqlx::PgConnection::connect(database_url).await?;
    static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");
    let has_history: bool =
        sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
            .fetch_one(&mut connection)
            .await?;
    let applied: Vec<i64> = if has_history {
        sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success")
            .fetch_all(&mut connection)
            .await?
    } else {
        Vec::new()
    };
    if MIGRATOR.iter().any(|m| !applied.contains(&m.version)) {
        let active:i64=sqlx::query_scalar("SELECT count(*) FROM pg_stat_activity WHERE datname=current_database() AND pid<>pg_backend_pid()").fetch_one(&mut connection).await?;
        anyhow::ensure!(
            active == 0,
            "pending migrations require stopping other database clients first"
        );
    }
    MIGRATOR.run(&mut connection).await.context("database migrations failed; incompatible databases need matching software or an explicit reset")?;
    Ok(())
}

pub async fn create_instance_database(database_url: &str) -> Result<()> {
    use sqlx::{Connection, migrate::MigrateDatabase};
    if !sqlx::Postgres::database_exists(database_url).await? {
        sqlx::Postgres::create_database(database_url).await?;
    }
    migrate_instance(database_url).await?;
    let mut connection = sqlx::PgConnection::connect(database_url).await?;
    sqlx::query("CREATE EXTENSION IF NOT EXISTS pg_stat_statements")
        .execute(&mut connection)
        .await?;
    Ok(())
}

fn shell_word(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// Unlike the best-effort [`stop_db`], instance shutdown must confirm exit.
pub fn stop_instance_database(local: &LocalPostgresConfig) -> Result<()> {
    stop_db(local)?;
    anyhow::ensure!(
        !is_db_running(local)?,
        "PostgreSQL did not stop; data and control state were retained"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::postgres_trust_scope;

    #[test]
    fn postgres_trust_scope_follows_listen_exposure() {
        assert_eq!(postgres_trust_scope("localhost"), "127.0.0.1/32");
        assert_eq!(postgres_trust_scope("127.0.0.1, ::1"), "127.0.0.1/32");
        assert_eq!(postgres_trust_scope("0.0.0.0"), "samenet");
        assert_eq!(postgres_trust_scope("*"), "samenet");
    }
}
