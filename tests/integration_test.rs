use std::net::TcpStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::OnceLock;
use std::time::Duration;
use testcontainers::bollard::models::PortBinding;
use testcontainers::core::{IntoContainerPort, WaitFor};
use testcontainers::runners::AsyncRunner;
use testcontainers::{ContainerAsync, GenericImage, ImageExt};

const CQL_PORT: u16 = 9042;
const ALTERNATOR_PORT: u16 = 8000;
const REST_PORT: u16 = 10000;

struct ScyllaDb {
    _container: Option<ContainerAsync<GenericImage>>,
    host: String,
    cql_port: u16,
    alternator_port: u16,
    rest_host: String,
    rest_port: u16,
}

type StartResult = Result<ScyllaDb, String>;

async fn start_scylla() -> StartResult {
    if let Ok(host) = std::env::var("SCYLLA_TEST_HOST") {
        let cql_port = std::env::var("SCYLLA_TEST_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(CQL_PORT);
        let alternator_port = std::env::var("SCYLLA_ALTERNATOR_TEST_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(ALTERNATOR_PORT);
        // NOTE: ScyllaDB serves the REST API on localhost by default, so a remote node needs
        //       '--api-address' set, or a tunnel to its REST API given by these variables
        let rest_host = std::env::var("SCYLLA_REST_TEST_HOST").unwrap_or_else(|_| host.clone());
        let rest_port = std::env::var("SCYLLA_REST_TEST_PORT")
            .ok()
            .and_then(|p| p.parse().ok())
            .unwrap_or(REST_PORT);

        eprintln!(
            "Using pre-existing ScyllaDB at {} (CQL: {}, Alternator: {}, REST: {}:{})",
            host, cql_port, alternator_port, rest_host, rest_port
        );
        return Ok(ScyllaDb {
            _container: None,
            host,
            cql_port,
            alternator_port,
            rest_host,
            rest_port,
        });
    }

    let image_registry =
        std::env::var("SCYLLADB_IMAGE_REGISTRY").unwrap_or_else(|_| "scylladb/scylla".into());
    let image_tag = std::env::var("SCYLLADB_IMAGE_TAG").unwrap_or_else(|_| "latest".into());
    eprintln!("Starting {}:{}", image_registry, image_tag);

    let container = GenericImage::new(&image_registry, &image_tag)
        .with_exposed_port(CQL_PORT.tcp())
        .with_exposed_port(ALTERNATOR_PORT.tcp())
        .with_exposed_port(REST_PORT.tcp())
        .with_wait_for(WaitFor::message_on_stderr("serving"))
        .with_cmd(vec![
            "--smp".to_string(),
            "1".to_string(),
            "--memory".to_string(),
            "512M".to_string(),
            "--overprovisioned".to_string(),
            "1".to_string(),
            "--skip-wait-for-gossip-to-settle".to_string(),
            "0".to_string(),
            "--broadcast-rpc-address".to_string(), // Avoids Latte trying to connect to the container's internal IP
            "127.0.0.1".to_string(),
            "--alternator-port".to_string(),
            ALTERNATOR_PORT.to_string(),
            "--alternator-write-isolation".to_string(),
            "always".to_string(),
            "--api-address".to_string(), // Makes the REST API reachable from the host
            "0.0.0.0".to_string(),
        ])
        // NOTE: publish the administrative REST API on localhost only, at a random port
        .with_host_config_modifier(|host_config| {
            host_config.port_bindings.get_or_insert_default().insert(
                format!("{REST_PORT}/tcp"),
                Some(vec![PortBinding {
                    host_ip: Some("127.0.0.1".to_string()),
                    host_port: None,
                }]),
            );
        })
        .with_startup_timeout(Duration::from_secs(120))
        .start()
        .await
        .map_err(|e| format!("failed to start ScyllaDB container: {e}"))?;

    let cql_port = container
        .get_host_port_ipv4(CQL_PORT.tcp())
        .await
        .map_err(|e| format!("failed to get mapped CQL port: {e}"))?;

    let alternator_port = container
        .get_host_port_ipv4(ALTERNATOR_PORT.tcp())
        .await
        .map_err(|e| format!("failed to get mapped Alternator port: {e}"))?;

    let rest_port = container
        .get_host_port_ipv4(REST_PORT.tcp())
        .await
        .map_err(|e| format!("failed to get mapped REST API port: {e}"))?;

    let host = String::from("127.0.0.1");

    wait_for_port_readiness(&host, cql_port).await;
    wait_for_port_readiness(&host, alternator_port).await;
    let rest_host = host.clone();

    Ok(ScyllaDb {
        _container: Some(container),
        host,
        cql_port,
        alternator_port,
        rest_host,
        rest_port,
    })
}

async fn wait_for_port_readiness(host: &str, port: u16) {
    let addr = format!("{}:{}", host, port);
    for attempt in 0..60 {
        if TcpStream::connect(&addr).is_ok() {
            eprintln!("ScyllaDB ready on {} (attempt {})", addr, attempt + 1);
            return;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        if attempt > 0 && attempt % 10 == 0 {
            eprintln!("Still waiting for ScyllaDB on {}...", addr);
        }
    }
    panic!("ScyllaDB did not become ready on {} within 120s", addr);
}

#[derive(Copy, Clone, Debug)]
enum LatteVariant {
    Cql,
    Alternator,
}

impl LatteVariant {
    fn binary_name(&self) -> &'static str {
        match self {
            LatteVariant::Cql => "latte",
            LatteVariant::Alternator => "latte-alternator",
        }
    }

    fn binary_path(&self) -> String {
        format!(
            "{}/target/release/{}",
            env!("CARGO_MANIFEST_DIR"),
            self.binary_name()
        )
    }

    fn ensure_built(&self) {
        static BUILT_CQL: OnceLock<bool> = OnceLock::new();
        static BUILT_ALT: OnceLock<bool> = OnceLock::new();

        let (lock, extra_args): (&OnceLock<bool>, &[&str]) = match self {
            LatteVariant::Cql => (&BUILT_CQL, &[]),
            LatteVariant::Alternator => (
                &BUILT_ALT,
                &["--no-default-features", "--features", "alternator"],
            ),
        };

        lock.get_or_init(|| {
            let status = Command::new("cargo")
                .args(["build", "--release", "--bin", self.binary_name()])
                .args(extra_args)
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .status()
                .expect("Failed to invoke cargo build");

            assert!(
                status.success(),
                "cargo build failed for {}",
                self.binary_name()
            );
            true
        });
    }

    fn endpoint_arg(&self, db: &ScyllaDb) -> String {
        match self {
            LatteVariant::Cql => format!("{}:{}", db.host, db.cql_port),
            LatteVariant::Alternator => format!("http://{}:{}", db.host, db.alternator_port),
        }
    }

    fn schema(&self, db: &ScyllaDb, workload: &str, extra_args: &[&str]) -> CommandResult {
        self.ensure_built();

        let mut cmd = Command::new(self.binary_path());
        cmd.args(["schema", workload, &self.endpoint_arg(db)])
            .args(extra_args)
            .current_dir(env!("CARGO_MANIFEST_DIR"));

        println!("Running '{:?}'", cmd);
        let result = run_command(cmd);

        assert!(
            result.status.success(),
            "'{} schema' failed:\n{}",
            self.binary_name(),
            result.output
        );
        result
    }

    /// Unlike `run`, the `load` command takes no cycle count - it uses the one
    /// the workload's `prepare` function puts on the context.
    fn load(&self, db: &ScyllaDb, workload: &str, extra_args: &[&str]) -> CommandResult {
        self.ensure_built();

        let mut cmd = Command::new(self.binary_path());
        cmd.args(["load", workload, &self.endpoint_arg(db)])
            .args(extra_args)
            .current_dir(env!("CARGO_MANIFEST_DIR"));

        println!("Running '{:?}'", cmd);
        let result = run_command(cmd);

        eprintln!("'{} load' output:\n{}", self.binary_name(), result.output);
        result
    }

    fn run(
        &self,
        db: &ScyllaDb,
        workload: &str,
        duration: &str,
        extra_args: &[&str],
    ) -> CommandResult {
        self.ensure_built();

        let mut cmd = Command::new(self.binary_path());
        cmd.args([
            "run",
            workload,
            &self.endpoint_arg(db),
            "--duration",
            duration,
            "--warmup",
            "0s",
            "-q",
        ])
        .args(extra_args)
        .current_dir(env!("CARGO_MANIFEST_DIR"));

        println!("Running '{:?}'", cmd);
        let result = run_command(cmd);

        eprintln!("'{} run' output:\n{}", self.binary_name(), result.output);
        result
    }
}

fn workload_path(name: &str) -> String {
    format!("{}/workloads/{}", env!("CARGO_MANIFEST_DIR"), name)
}

struct CommandResult {
    status: ExitStatus,
    output: String,
}

fn run_command(mut cmd: Command) -> CommandResult {
    unsafe {
        cmd.pre_exec(|| {
            // Redirect stderr (fd 2) to stdout (fd 1) so both streams share one pipe
            extern "C" {
                fn dup2(oldfd: i32, newfd: i32) -> i32;
            }
            if dup2(1, 2) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let output = cmd
        .stdout(Stdio::piped())
        .output()
        .expect("Failed to run command");

    let result = CommandResult {
        status: output.status,
        output: String::from_utf8_lossy(&output.stdout).into_owned(),
    };
    assert_no_unprepared_statement_errors(&result);
    result
}

/// The server answers with this when it evicted a statement that latte prepared,
/// which happens once latte prepares a statement per unique CQL text. Latte
/// retries it away, so it never reaches the 'Errors' stat - fail the test on the
/// log lines instead, or the regression stays invisible.
fn assert_no_unprepared_statement_errors(result: &CommandResult) {
    let offending = unprepared_statement_errors(&result.output);
    assert!(
        offending.is_empty(),
        "latte hit {} 'unprepared statement' error(s):\n{}",
        offending.len(),
        offending.join("\n")
    );
}

fn unprepared_statement_errors(output: &str) -> Vec<&str> {
    output
        .lines()
        .filter(|line| {
            line.contains("Tried to execute a prepared statement that is not prepared")
                || line.contains("No prepared statement with ID")
        })
        .collect()
}

/// The guard above only fires when the server happens to evict a statement
/// mid-run, which is racy, so pin the detection itself to a real log sample.
#[test]
fn detects_unprepared_statement_errors_in_output() {
    let error_line = concat!(
        "2026-09-22 15:20:24.673: [ERROR][Attempt 0/10][Retry in 83 ms] Failed to ",
        "execute query \"SELECT pk, ck FROM latte.validation WHERE pk = ",
        "1295690196338469474 LIMIT 14\" with params []: Database returned an error: ",
        "Tried to execute a prepared statement that is not prepared. Driver should ",
        "prepare it again, Error message: No prepared statement with ID ",
        "4e6dd9dd6c7a3112fbd673f2944783bc found.",
    );
    let stats_line = "   0.144      1000         0      6946           2.390     6.156";
    let sample = format!("{error_line}\n{stats_line}");
    assert_eq!(unprepared_statement_errors(&sample).len(), 1);

    // A clean run, and latte's own 'unknown prepare key' error, must not trip it.
    assert!(unprepared_statement_errors("Prepared statement not found: p_stmt__get").is_empty());
    assert!(unprepared_statement_errors("   0.144  1000  0  6946").is_empty());
}

fn assert_latte_success(result: &CommandResult) {
    assert!(
        result.status.success(),
        "latte failed (exit {:?}):\n{}",
        result.status.code(),
        result.output
    );
}

/// Extracts an integer stat from a summary row such as "Errors [op] 0".
fn summary_stat(result: &CommandResult, label: &str) -> u64 {
    result
        .output
        .lines()
        .find_map(|line| {
            let mut words = line.split_whitespace();
            if words.next() == Some(label) {
                words.last().map(str::to_string)
            } else {
                None
            }
        })
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| {
            panic!(
                "no integer {label} stat in latte output:\n{}",
                result.output
            )
        })
}

/// Extracts the value of a run report setting row such as "Connections 4".
/// The label may contain spaces; the value is the last word of the row.
fn report_setting(result: &CommandResult, label: &str) -> String {
    result
        .output
        .lines()
        .find_map(|line| {
            line.trim_start()
                .strip_prefix(label)
                .and_then(|rest| rest.split_whitespace().last())
                .map(str::to_string)
        })
        .unwrap_or_else(|| panic!("no '{label}' setting in latte output:\n{}", result.output))
}

/// A `run` command exits successfully even when workload operations fail, so
/// checking the exit status is not enough - the error count must be zero.
fn assert_no_errors(result: &CommandResult) {
    let errors = summary_stat(result, "Errors");
    assert_eq!(
        errors, 0,
        "latte reported {errors} errors:\n{}",
        result.output
    );
}

fn assert_has_throughput_metrics(result: &CommandResult) {
    assert!(
        result.output.contains("thrpt")
            || result.output.contains("op/s")
            || result.output.contains("req/s"),
        "Expected throughput metrics in latte output:\n{}",
        result.output
    );
}

/// Writes a mini binary dataset: header (count, dimension as u32 LE), then
/// count * dimension little-endian f32 values.
fn binary_dataset_file(count: u32, dim: u32) -> tempfile::NamedTempFile {
    let mut data = Vec::with_capacity(8 + (count * dim * 4) as usize);
    data.extend_from_slice(&count.to_le_bytes());
    data.extend_from_slice(&dim.to_le_bytes());
    for i in 0..count * dim {
        data.extend_from_slice(&(i as f32).to_le_bytes());
    }
    let datafile = tempfile::NamedTempFile::new().expect("temp data file");
    std::fs::write(datafile.path(), &data).expect("write data file");
    datafile
}

#[tokio::test]
#[ignore]
async fn test_latte_alternator_binary_file_workload() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Alternator;
    let workload = workload_path("integration_tests/binary_file_alternator.rn");
    let duration = "10000";

    let datafile = binary_dataset_file(1000, 4);
    let datafile_param = format!("datafile=\"{}\"", datafile.path().display());

    println!("\n[TEST-INFO] Phase 1: Create the schema ({:?})", latte);
    latte.schema(&db, &workload, &["-P", datafile_param.as_str()]);

    println!("\n[TEST-INFO] Phase 2: Insert records read from the binary file");
    // More than one latte thread, so the per-worker file handle opening runs
    // on worker-cloned contexts.
    let insert_result = latte.run(
        &db,
        &workload,
        duration,
        &["-f=insert", "--threads", "2", "-P", datafile_param.as_str()],
    );
    assert_latte_success(&insert_result);
    assert_no_errors(&insert_result);
    assert_has_throughput_metrics(&insert_result);

    println!("\n[TEST-INFO] Phase 3: Read the inserted items back");
    let get_result = latte.run(
        &db,
        &workload,
        duration,
        &["-f=get", "--threads", "2", "-P", datafile_param.as_str()],
    );
    assert_latte_success(&get_result);
    assert_no_errors(&get_result);
    assert_eq!(
        summary_stat(&get_result, "Rows"),
        summary_stat(&get_result, "Requests"),
        "some reads found no row:\n{}",
        get_result.output
    );
    assert_has_throughput_metrics(&get_result);
}

#[tokio::test]
#[ignore]
async fn test_latte_cql_binary_file_workload() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Cql;
    let workload = workload_path("integration_tests/binary_file.rn");
    let duration = "10000";

    let datafile = binary_dataset_file(1000, 4);
    let datafile_param = format!("datafile=\"{}\"", datafile.path().display());

    println!("\n[TEST-INFO] Phase 1: Create the schema ({:?})", latte);
    let rf_args: &[&str] = match db._container {
        Some(_) => &["-P", "replication_factor=1"], // Running in a single container
        None => &[],
    };
    let schema_args = [&["-P", datafile_param.as_str()], rf_args].concat();
    latte.schema(&db, &workload, &schema_args);

    println!("\n[TEST-INFO] Phase 2: Insert records read from the binary file");
    // More than one latte thread, so the per-worker file handle opening runs
    // on worker-cloned contexts.
    let insert_result = latte.run(
        &db,
        &workload,
        duration,
        &["-f=insert", "--threads", "2", "-P", datafile_param.as_str()],
    );
    assert_latte_success(&insert_result);
    assert_no_errors(&insert_result);
    assert_has_throughput_metrics(&insert_result);

    println!("\n[TEST-INFO] Phase 3: Read the inserted rows back");
    let get_result = latte.run(
        &db,
        &workload,
        duration,
        &["-f=get", "--threads", "2", "-P", datafile_param.as_str()],
    );
    assert_latte_success(&get_result);
    assert_no_errors(&get_result);
    assert_eq!(
        summary_stat(&get_result, "Rows"),
        summary_stat(&get_result, "Requests"),
        "some reads found no row:\n{}",
        get_result.output
    );
    assert_has_throughput_metrics(&get_result);
}

/// The `load` command gets its cycle count from `ctx.load_cycle_count`, which
/// the workload's `prepare` function assigns inside the Rune VM. Regression
/// test for https://github.com/scylladb/latte/issues/224, where that write
/// stayed in the VM, so `load` ran zero cycles, wrote nothing and still exited
/// successfully.
#[tokio::test]
#[ignore]
async fn test_latte_cql_load_command() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Cql;
    let workload = workload_path("integration_tests/load_cycle_count.rn");
    let row_count = "-P=row_count=1000";

    println!("\n[TEST-INFO] Phase 1: Create the schema");
    latte.schema(&db, &workload, &[row_count]);

    println!("\n[TEST-INFO] Phase 2: Load the rows");
    let load_result = latte.load(&db, &workload, &[row_count, "-q"]);
    assert_latte_success(&load_result);

    // A zero cycle count is exactly the failure mode of #224, and it is silent:
    // the command exits successfully having written nothing.
    println!("\n[TEST-INFO] Phase 3: All the rows must have been written");
    let validation_result = latte.run(&db, &workload, "1", &[row_count, "-f=validate_count"]);
    assert_latte_success(&validation_result);
    assert_no_errors(&validation_result);
}

#[tokio::test]
#[ignore]
async fn test_latte_cql_data_validation_workload() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Cql;
    let workload = workload_path("data_validation.rn");
    let duration = "50000";

    println!("\n[TEST-INFO] Phase 1: Create the schema ({:?})", latte);
    let extra_args: &[&str] = match db._container {
        Some(_) => &["-P", "replication_factor=1"], // Running in a single container
        None => &[],
    };
    latte.schema(&db, &workload, extra_args);

    println!("\n[TEST-INFO] Phase 2: Data population");
    let populate_result = latte.run(&db, &workload, duration, &["-f=insert"]);
    assert_latte_success(&populate_result);
    assert_has_throughput_metrics(&populate_result);

    println!("\n[TEST-INFO] Phase 3: Data validation");
    let data_validation_result = latte.run(&db, &workload, duration, &["-f=get_by_ck"]);
    assert_latte_success(&data_validation_result);
    assert_has_throughput_metrics(&data_validation_result);
}

/// Query error messages must show the actual query parameter values. They are
/// built while native async functions are polled, where the Rune VM environment
/// is not set, so formatting the values with Rune's `Debug` impl used to print
/// "<... object at 0x...: Missing interface environment>" for every non-scalar one.
/// The server rejects a non-conditional write at the SERIAL consistency level only
/// at execution time, which makes the error message carry all the insert params.
#[tokio::test]
#[ignore]
async fn test_latte_cql_query_error_shows_params() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Cql;
    let workload = workload_path("data_validation.rn");

    println!("\n[TEST-INFO] Phase 1: Create the schema ({:?})", latte);
    let extra_args: &[&str] = match db._container {
        Some(_) => &["-P", "replication_factor=1"], // Running in a single container
        None => &[],
    };
    latte.schema(&db, &workload, extra_args);

    println!("\n[TEST-INFO] Phase 2: Run an insert the server rejects");
    let result = latte.run(
        &db,
        &workload,
        "1",
        &[
            "-f=insert",
            "--consistency=SERIAL",
            "--retry-number=1",
            "--retry-interval=10ms",
        ],
    );
    // A failed query which is not an overload error stops the run
    assert!(
        !result.status.success(),
        "the insert was expected to fail:\n{}",
        result.output
    );
    assert!(
        result.output.contains("Failed to execute query")
            && result
                .output
                .contains("You must use conditional updates for serializable writes"),
        "no expected query execution error in latte output:\n{}",
        result.output
    );
    assert!(
        !result.output.contains("Missing interface environment"),
        "query params were not formatted:\n{}",
        result.output
    );
    // The 'col_duration' string value the workload generates for the first cycle
    assert!(
        result.output.contains("\"2y3mo2w6d23h59m\""),
        "no string query param value in latte output:\n{}",
        result.output
    );
}

/// Item conversion error messages must show the offending rune values. The conversion
/// runs while the 'put' native async function is polled, where the Rune VM environment
/// is not set. The workload panics, failing the run, if an error message misses the value.
#[tokio::test]
#[ignore]
async fn test_latte_alternator_conversion_errors_workload() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Alternator;
    let workload = workload_path("integration_tests/conversion_errors_alternator.rn");

    println!("\n[TEST-INFO] Phase 1: Create the schema ({:?})", latte);
    latte.schema(&db, &workload, &[]);

    println!("\n[TEST-INFO] Phase 2: Put the items which fail the conversion");
    let result = latte.run(&db, &workload, "100", &[]);
    assert_latte_success(&result);
    assert_no_errors(&result);
    assert!(
        !result.output.contains("Missing interface environment"),
        "rune values were not formatted:\n{}",
        result.output
    );
}

#[tokio::test]
#[ignore]
async fn test_latte_alternator_type_validation_workload() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Alternator;
    let workload = workload_path("alternator/type_validation.rn");
    let duration = "50000";

    println!("\n[TEST-INFO] Phase 1: Create the schema ({:?})", latte);
    latte.schema(&db, &workload, &[]);

    println!("\n[TEST-INFO] Phase 2: Run type validation workload");
    let result = latte.run(&db, &workload, duration, &[]);
    assert_latte_success(&result);
    assert_has_throughput_metrics(&result);
}

/// Tests that `return` inside if/else and match arms in async functions
/// compiles and executes correctly. This directly exercises the rune compiler
/// divergence fix for both expr_if and expr_match
/// Ref: https://github.com/rune-rs/rune/issues/1016
#[tokio::test]
#[ignore]
async fn test_rune_return_in_diverging_branches() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Cql;
    let workload = workload_path("integration_tests/return_statement.rn");
    let duration = "5000";

    println!("\n[TEST-INFO] Phase 1: Create the schema ({:?})", latte);
    latte.schema(&db, &workload, &[]);

    println!("\n[TEST-INFO] Phase 2: Write (exercises return in if/else and match)");
    let write_result = latte.run(&db, &workload, duration, &["-f", "write"]);
    assert_latte_success(&write_result);
    assert_has_throughput_metrics(&write_result);

    println!("\n[TEST-INFO] Phase 3: Read (exercises return in if/else)");
    let read_result = latte.run(&db, &workload, duration, &["-f", "read"]);
    assert_latte_success(&read_result);
    assert_has_throughput_metrics(&read_result);
}

#[tokio::test]
#[ignore]
async fn test_latte_cql_shard_aware_port_range_and_reuse_address() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Cql;
    let workload = workload_path("data_validation.rn");

    println!("\n[TEST-INFO] Phase 1: Create the schema ({:?})", latte);
    let extra_args: &[&str] = match db._container {
        Some(_) => &["-P", "replication_factor=1"], // Running in a single container
        None => &[],
    };
    latte.schema(&db, &workload, extra_args);

    println!("\n[TEST-INFO] Phase 2: Run with the driver defaults");
    let result = latte.run(&db, &workload, "5000", &["-f=insert", "--connections=4"]);
    assert_latte_success(&result);
    assert_no_errors(&result);
    assert_has_throughput_metrics(&result);
    assert_eq!(report_setting(&result, "Local port range"), "49152..65535");
    assert_eq!(report_setting(&result, "TCP SO_REUSEADDR"), "false");

    println!("\n[TEST-INFO] Phase 3: Run with a widened shard-aware port range and SO_REUSEADDR");
    let result = latte.run(
        &db,
        &workload,
        "5000",
        &[
            "-f=insert",
            "--connections=4",
            "--shard-aware-port-range=1024..65535",
            "--tcp-reuse-address",
        ],
    );
    assert_latte_success(&result);
    assert_no_errors(&result);
    assert_has_throughput_metrics(&result);
    // The run report must show both options as they were given.
    assert_eq!(report_setting(&result, "Local port range"), "1024..65535");
    assert_eq!(report_setting(&result, "TCP SO_REUSEADDR"), "true");
}

/// Runs a workload with each replica choice and a custom tokio event interval, and checks
/// both in the run report. The choice by requests in flight needs 2 or more replicas, so it
/// takes effect on a cluster and not on a single container.
#[tokio::test]
#[ignore]
async fn test_latte_cql_replica_selection_and_event_interval() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Cql;
    let workload = workload_path("data_validation.rn");
    let extra_args: &[&str] = match db._container {
        Some(_) => &["-P", "replication_factor=1"], // Running in a single container
        None => &[],
    };
    latte.schema(&db, &workload, extra_args);

    for replica_selection in ["least-in-flight", "random"] {
        let result = latte.run(
            &db,
            &workload,
            "5000",
            &[
                "-f=insert",
                "--threads=2",
                &format!("--replica-selection={replica_selection}"),
                "--tokio-event-interval=8",
            ],
        );
        assert_latte_success(&result);
        assert_no_errors(&result);
        assert_has_throughput_metrics(&result);
        assert_eq!(
            report_setting(&result, "Replica selection"),
            replica_selection
        );
        assert_eq!(report_setting(&result, "Tokio event interval"), "8");
    }
}

/// The replica choice by requests in flight is rejected with a rack before latte reads the
/// workload or connects, and a random choice is not. Needs no database.
#[cfg(feature = "cql")]
#[test]
fn test_latte_cql_replica_selection_least_in_flight_is_rejected_with_rack() {
    let run = |replica_selection: &str| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_latte"));
        cmd.args([
            "run",
            "no_such_workload.rn",
            "--datacenter=dc1",
            "--rack=rack1",
            &format!("--replica-selection={replica_selection}"),
            "127.0.0.1",
        ]);
        run_command(cmd)
    };
    let conflict = "'--replica-selection least-in-flight' cannot be used with '--rack'";

    let result = run("least-in-flight");
    assert_eq!(result.status.code(), Some(2), "{}", result.output);
    assert!(result.output.contains(conflict), "{}", result.output);

    // It gets past the arguments and fails on the missing workload file.
    let result = run("random");
    assert_ne!(result.status.code(), Some(2), "{}", result.output);
    assert!(!result.output.contains(conflict), "{}", result.output);
    assert!(
        result.output.contains("no_such_workload.rn"),
        "{}",
        result.output
    );
}

/// Covers the rows number validation of the 'execute_prepared_with_validation'
/// and 'execute_with_validation' context functions against multi-row partitions
/// of different sizes. Its 'get_many' and 'count' functions pass the unsigned
/// 'partition.rows_num' value as a validation argument, which used to be
/// rejected by the validation arguments parser.
#[tokio::test]
#[ignore]
async fn test_latte_cql_row_count_validation_workload() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Cql;
    let workload = workload_path("row_count_validation.rn");
    let duration = "1000";

    // 100 partitions of 4 rows and 100 partitions of 6 rows
    #[rustfmt::skip]
    let mut args: Vec<&str> = vec![
        "-P", "row_count=1000",
        "-P", "rows_per_partition=1",
        "-P", "partition_sizes=\"50:4,50:6\"",
    ];
    if db._container.is_some() {
        args.extend(["-P", "replication_factor=1"]); // Running in a single container
    }

    println!("\n[TEST-INFO] Phase 1: Create the schema ({:?})", latte);
    latte.schema(&db, &workload, &args);

    println!("\n[TEST-INFO] Phase 2: Data population");
    let mut populate_args = args.clone();
    populate_args.push("-f=insert");
    let populate_result = latte.run(&db, &workload, duration, &populate_args);
    assert_latte_success(&populate_result);
    assert_no_errors(&populate_result);
    assert_has_throughput_metrics(&populate_result);

    // Both statement kinds go through the same validation arguments parser.
    for use_prepared_statements in ["true", "false"] {
        for function in ["get", "get_many", "count"] {
            println!(
                "\n[TEST-INFO] Phase 3: Data validation using '{function}' \
                 (use_prepared_statements={use_prepared_statements})"
            );
            let mut validation_args = args.clone();
            let function_arg = format!("-f={function}");
            let prepared_arg = format!("use_prepared_statements={use_prepared_statements}");
            validation_args.push(&function_arg);
            validation_args.extend(["-P", &prepared_arg]);
            let validation_result = latte.run(&db, &workload, duration, &validation_args);
            assert_latte_success(&validation_result);
            assert_no_errors(&validation_result);
        }
    }
}

/// Calls the ScyllaDB REST API of the node the tests connect to and returns the response body
async fn scylla_rest(db: &ScyllaDb, method: reqwest::Method, path: &str) -> String {
    let url = format!("http://{}:{}{}", db.rest_host, db.rest_port, path);
    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .expect("REST API client")
        .request(method, &url)
        .send()
        .await
        .unwrap_or_else(|e| {
            panic!(
                "failed to call the REST API at {url}: {e}\n\
                 Run ScyllaDB with '--api-address', or set SCYLLA_REST_TEST_HOST and \
                 SCYLLA_REST_TEST_PORT to a tunnel to its REST API"
            )
        });
    let status = response.status();
    let body = response.text().await.expect("REST API response body");
    assert!(
        status.is_success(),
        "REST API call {url} failed with {status}: {body}"
    );
    body
}

/// Writes the values of 'latte::compressible_blob' and 'latte::compressible_text' to a table
/// compressed with LZ4 and reads them back. The workload fails the reads if a value differs
/// from the generated one. Then it checks that ScyllaDB compresses them.
#[tokio::test]
#[ignore]
async fn test_latte_cql_compressible_data_workload() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Cql;
    let workload = workload_path("integration_tests/compressible_data.rn");
    let row_count = "1000";
    // NOTE: a keyspace of the test, recreated, so the compression ratio covers this run only
    let keyspace = "latte_compressible_data";
    let keyspace_param = format!("keyspace=\"{keyspace}\"");

    let mut args: Vec<&str> = vec!["-P", &keyspace_param];
    if db._container.is_some() {
        args.extend(["-P", "replication_factor=1"]); // Running in a single container
    }

    println!("\n[TEST-INFO] Phase 1: Create the schema ({:?})", latte);
    let mut schema_args = args.clone();
    schema_args.extend(["-P", "recreate_keyspace=true"]);
    latte.schema(&db, &workload, &schema_args);

    println!("\n[TEST-INFO] Phase 2: Insert the compressible values");
    let mut insert_args = args.clone();
    insert_args.push("-f=insert");
    let insert_result = latte.run(&db, &workload, row_count, &insert_args);
    assert_latte_success(&insert_result);
    assert_no_errors(&insert_result);
    assert_has_throughput_metrics(&insert_result);

    println!("\n[TEST-INFO] Phase 3: Read the values back, validating them");
    let mut get_args = args.clone();
    get_args.push("-f=get");
    let get_result = latte.run(&db, &workload, row_count, &get_args);
    assert_latte_success(&get_result);
    assert_no_errors(&get_result);
    assert_eq!(
        summary_stat(&get_result, "Rows"),
        summary_stat(&get_result, "Requests"),
        "some reads found no row:\n{}",
        get_result.output
    );

    println!("\n[TEST-INFO] Phase 4: ScyllaDB must compress the values");
    let flush_path = format!("/storage_service/keyspace_flush/{keyspace}?cf=compressible_data");
    scylla_rest(&db, reqwest::Method::POST, &flush_path).await;
    let ratio_path =
        format!("/column_family/metrics/compression_ratio/{keyspace}:compressible_data");
    let response = scylla_rest(&db, reqwest::Method::GET, &ratio_path).await;
    let ratio: f64 = response
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("no compression ratio in the REST API response: {response}"));
    println!("[TEST-INFO] SSTable compression ratio: {ratio}");
    // NOTE: LZ4 saves about 49% of the values, see the README. It cannot save more, because it
    //       shrinks only the repeated segments. The ratio of 20 runs of different cycle ranges
    //       was 0.510..=0.515, the range leaves room for the storage format changes.
    assert!(
        (0.48..=0.54).contains(&ratio),
        "SSTable compression ratio {ratio} is out of the expected 0.48..=0.54 range"
    );
}

/// `blob`, `compressible_blob` and blob columns read back give rune `Bytes`, not a list
/// of integers as before. The workload checks that the list operations which scripts did
/// on those values still work, and that bytes on the left of `==` with a list fail.
#[tokio::test]
#[ignore]
async fn test_latte_cql_blob_api_compat_workload() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Cql;
    let workload = workload_path("integration_tests/blob_api_compat.rn");
    let row_count = "1000";
    let args: &[&str] = match db._container {
        Some(_) => &["-P", "replication_factor=1"], // Running in a single container
        None => &[],
    };

    println!("\n[TEST-INFO] Phase 1: Create the schema ({:?})", latte);
    latte.schema(&db, &workload, args);

    println!("\n[TEST-INFO] Phase 2: Bind the bytes to blob, list and tuple columns");
    let insert_result = latte.run(&db, &workload, row_count, &[args, &["-f=insert"]].concat());
    assert_latte_success(&insert_result);
    assert_no_errors(&insert_result);

    println!("\n[TEST-INFO] Phase 3: Read the rows back, checking the list operations");
    let get_result = latte.run(&db, &workload, row_count, &[args, &["-f=get"]].concat());
    assert_latte_success(&get_result);
    assert_no_errors(&get_result);
    assert_eq!(
        summary_stat(&get_result, "Rows"),
        summary_stat(&get_result, "Requests"),
        "some reads found no row:\n{}",
        get_result.output
    );

    println!("\n[TEST-INFO] Phase 4: Bytes == list must fail the run");
    let eq_result = latte.run(&db, &workload, "1", &[args, &["-f=bytes_eq_list"]].concat());
    assert!(
        !eq_result.status.success(),
        "bytes == list was expected to fail:\n{}",
        eq_result.output
    );
    assert!(
        eq_result.output.contains(
            "Failed to execute script function bytes_eq_list: \
             Expected type `::std::bytes::Bytes` but found `::std::vec::Vec`"
        ),
        "no expected script error in latte output:\n{}",
        eq_result.output
    );
}

/// Alternator stores the `Bytes` of `blob` and `compressible_blob` as binary attribute
/// values. The byte lists they gave before failed the `put` conversion.
#[tokio::test]
#[ignore]
async fn test_latte_alternator_blob_api_compat_workload() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Alternator;
    let workload = workload_path("integration_tests/blob_api_compat_alternator.rn");
    let item_count = "1000";

    println!("\n[TEST-INFO] Phase 1: Create the schema ({:?})", latte);
    latte.schema(&db, &workload, &[]);

    println!("\n[TEST-INFO] Phase 2: Put the generated bytes");
    let insert_result = latte.run(&db, &workload, item_count, &["-f=insert"]);
    assert_latte_success(&insert_result);
    assert_no_errors(&insert_result);

    println!("\n[TEST-INFO] Phase 3: Read the items back, checking the stored type");
    let get_result = latte.run(&db, &workload, item_count, &["-f=get"]);
    assert_latte_success(&get_result);
    assert_no_errors(&get_result);
}

/// Extracts the `total_batches` value from the `set_partition_batch_size` info
/// line printed by the `prepare` function of a batched workload.
fn parse_total_batches(result: &CommandResult) -> u64 {
    result
        .output
        .lines()
        .find(|line| line.contains("set_partition_batch_size:"))
        .and_then(|line| line.split("total_batches=").nth(1))
        .and_then(|value| value.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("no total_batches in latte output:\n{}", result.output))
}

/// Writes data in single-partition LOGGED batches via the partition row
/// distribution preset, then validates it through the row-granular API.
/// The validation phases are the real assertions: they fail if a single row
/// landed in a wrong partition, got dropped or got written twice.
#[tokio::test]
#[ignore]
async fn test_latte_cql_batch_partition_workload() {
    let db = start_scylla().await.expect("Failed to start ScyllaDB");

    let latte = LatteVariant::Cql;
    let workload = workload_path("batch_partition_validation.rn");
    let row_count = "1000";

    #[rustfmt::skip]
    let cases: [(&str, &[&str]); 2] = [
        (
            "even",
            &[
                "-P", &format!("row_count={row_count}"),
                "-P", "rows_per_partition=5",
                "-P", "partition_sizes=\"100:1\"",
                "-P", "batch_size=2",
            ],
        ),
        (
            "skewed-ragged",
            &[
                "-P", &format!("row_count={row_count}"),
                "-P", "rows_per_partition=2",
                "-P", "partition_sizes=\"50:1,30:2,20:5\"",
                "-P", "batch_size=3",
            ],
        ),
    ];

    for (label, params) in cases {
        println!("\n[TEST-INFO] ===== case '{label}' =====");
        let mut args: Vec<&str> = params.to_vec();
        // NOTE: use unique keyspace to be able to recreate it
        args.extend(["-P", "keyspace=\"latte_batch_partition_validation\""]);
        if db._container.is_some() {
            args.extend(["-P", "replication_factor=1"]); // Running in a single container
        }

        println!("\n[TEST-INFO] Phase 1: Create the schema ({:?})", latte);
        let mut schema_args = args.clone();
        schema_args.extend(["-P", "recreate_keyspace=true", "-P", "tablets=false"]);
        latte.schema(&db, &workload, &schema_args);

        println!("\n[TEST-INFO] Phase 2: Discover the number of batches");
        let mut populate_args = args.clone();
        populate_args.push("-f=insert_batch");
        let probe_result = latte.run(&db, &workload, "1", &populate_args);
        assert_latte_success(&probe_result);
        let total_batches = parse_total_batches(&probe_result);
        println!("[TEST-INFO] total_batches={total_batches}");

        println!("\n[TEST-INFO] Phase 3: Data population using batches");
        let populate_result = latte.run(&db, &workload, &total_batches.to_string(), &populate_args);
        assert_latte_success(&populate_result);
        assert_no_errors(&populate_result);
        assert_has_throughput_metrics(&populate_result);

        for function in ["get_many", "get_by_ck", "count"] {
            println!("\n[TEST-INFO] Phase 4: Data validation using '{function}'");
            let mut validation_args = args.clone();
            let function_arg = format!("-f={function}");
            validation_args.push(&function_arg);
            let validation_result = latte.run(&db, &workload, row_count, &validation_args);
            assert_latte_success(&validation_result);
            assert_no_errors(&validation_result);
        }

        println!("\n[TEST-INFO] Phase 5: Time based duration must be accepted");
        let timed_result = latte.run(&db, &workload, "5s", &populate_args);
        assert_latte_success(&timed_result);
        assert_no_errors(&timed_result);

        println!("\n[TEST-INFO] Phase 6: Overrunning the number of batches is safe");
        let overrun_result = latte.run(
            &db,
            &workload,
            &(total_batches * 3).to_string(),
            &populate_args,
        );
        assert_latte_success(&overrun_result);
        assert_no_errors(&overrun_result);

        println!("\n[TEST-INFO] Phase 7: Data is still valid after the wraparounds");
        let mut validation_args = args.clone();
        validation_args.push("-f=get_many");
        let validation_result = latte.run(&db, &workload, row_count, &validation_args);
        assert_latte_success(&validation_result);
        assert_no_errors(&validation_result);
    }
}
