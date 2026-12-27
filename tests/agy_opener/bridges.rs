//! The opener runs one bridge per Antigravity worker, alone or inside the bridge of a controller.

use super::*;
use courier_core::adapter::local_bridge::LocalBridgeAdapter;
use courier_core::AdapterOutcomeKind::{DeliveryUncertain, VerifiedStarted};
use courier_core::{AdapterDeliverOutcome, CourierAdapter, DeliverRequest};
use courier_testkit::agy::{agentapi, converse, wake};
use std::os::unix::net::UnixStream;
use std::time::Instant;

const CHIEF: &str = "11111111-2222-4333-8444-555555555555";
const W1: &str = "66666666-7777-4888-8999-aaaaaaaaaaaa";
const SIDECAR: &str = "bridge --target chief agy-sidecar --transcript-root @/brain \
                       --agentapi-bin @/agentapi --confirm-wait-ms 500";

fn target(id: &str, session: &str) -> String {
    let worker = id.rsplit('.').next().unwrap();
    format!(
        "[[targets]]\nid = \"{id}\"\nsession_id = \"{session}\"\n\
         inbox_dir = \"@/mail/project-alpha/mailbox-{worker}\"\n\
         [targets.adapter]\ntype = \"local_bridge\"\n"
    )
}

/// A home with the talking conversation of a controller, and with `@/agentapi`.
fn chief_home() -> Lab {
    let lab = home();
    agentapi(&lab);
    converse(&lab, CHIEF);
    lab.configure(&target("chief", CHIEF));
    lab
}

fn answers(lab: &Lab, seat: &str) -> bool {
    UnixStream::connect(lab.path(&format!("state/bridges/{seat}.sock"))).is_ok()
}

fn wait_for_bridge(lab: &Lab, seat: &str) {
    assert!(wait_until(LIMIT, || answers(lab, seat)), "{seat}: {}", lab.read("log"));
}

async fn deliver(lab: &Lab, seat: &str, request: DeliverRequest) -> AdapterDeliverOutcome {
    let socket = lab.path(&format!("state/bridges/{seat}.sock"));
    let outcome = LocalBridgeAdapter::new(socket, 15_000).deliver(&request).await;
    outcome.unwrap()
}

async fn arrives(lab: &Lab, seat: &str, request: DeliverRequest) {
    let outcome = deliver(lab, seat, request).await;
    assert_eq!(outcome.kind, VerifiedStarted, "{outcome:?}\n{}", lab.read("log"));
}

/// Stands for `agent-courier bridge`: notes its arguments and process, and when it is ended.
const BRIDGE: &str = r#"#!/bin/sh
args=$*
while [ "$1" != --target ]; do shift; done
echo "$args" >"@/args-$2"
echo $$ >"@/pid-$2"
trap 'touch "@/ended-$2"; exit 0' TERM INT
while :; do sleep 1; done
"#;

#[tokio::test(flavor = "multi_thread")]
async fn a_bridge_follows_its_antigravity_worker_in_the_configuration() {
    let (lab, server) = (home(), LanguageServer::start().await);
    lab.script("courier", BRIDGE);
    let open = "2026-12-26\topen\n";
    let workers = format!(
        "name\tvendor\tmodel\teffort\thost\tsession_id\topened\tstate\n\
         controller\tclaude\tfable\thigh\thost-a\t11111111-1111-4111-8111-111111111111\t{open}\
         claude1\tclaude\tsonnet\thigh\thost-a\t22222222-2222-4222-8222-222222222222\t{open}\
         w1\tantigravity\tgemini-4-carbon-high\thigh\thost-a\t{W1}\t{open}"
    );
    write(lab.path("mail/project-alpha/WORKERS.tsv"), workers, 0o600);
    let codex = target("alpha.cdx1", "44444444-4444-4444-8444-444444444444");
    let codex = codex.replace("local_bridge\"", "codex_ws\"\nws_url = \"ws://127.0.0.1:18796\"");
    let others = [
        target("main", "00000000-0000-4000-8000-000000000000"),
        target("alpha.controller", "11111111-1111-4111-8111-111111111111"),
        target("alpha.claude1", "22222222-2222-4222-8222-222222222222"),
        target("alpha.unknown1", "55555555-5555-4555-8555-555555555555"),
        codex,
    ];
    lab.configure(&(others.concat() + &target("alpha.w1", W1)));
    let args =
        format!("{OPENER} --courier-config @/config.toml --courier-bin @/courier --agentapi-bin custom-agentapi");
    let mut opener = start(&lab, &server, &args);
    lab.wait_for_file("pid-alpha.w1");
    sleep(Duration::from_millis(200));
    let started = fs::read_dir(lab.path("")).unwrap().flatten();
    let started = started.filter(|file| file.file_name().to_string_lossy().starts_with("pid-"));
    assert_eq!(started.count(), 1, "only the Antigravity worker gets a bridge");
    let args = lab.read("args-alpha.w1");
    for part in ["bridge", "--target alpha.w1", "agy-sidecar", "--agentapi-bin custom-agentapi"] {
        assert!(args.contains(part), "{args}");
    }
    assert!(!args.contains(TOKEN));

    // A configuration that cannot be read ends nothing.
    let pid: i32 = lab.read("pid-alpha.w1").trim().parse().unwrap();
    let runs = || !lab.path("ended-alpha.w1").exists() && unsafe { libc::kill(pid, 0) } == 0;
    lab.configure("[[targets]\nid = [broken\n");
    sleep(Duration::from_millis(1200));
    assert!(runs());
    chmod(&lab, "config.toml", 0o000);
    write(lab.path("poke"), "", 0o600);
    sleep(Duration::from_millis(1200));
    chmod(&lab, "config.toml", 0o600);
    assert!(runs());
    assert!(!lab.read("log").trim().is_empty(), "it says so");

    // A worker without a row in the table is known by its transcript folder.
    let next = "66666666-6666-4666-8666-666666666666";
    fs::create_dir(lab.path("brain").join(next)).unwrap();
    lab.configure(&target("alpha.w2", next));
    lab.wait_for_file("ended-alpha.w1");
    lab.wait_for_file("pid-alpha.w2");
    opener.stop();
    lab.wait_for_file("ended-alpha.w2");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_opener_runs_its_own_program_as_bridge() {
    let (lab, server) = (home(), LanguageServer::start().await);
    fs::create_dir(lab.path("brain").join(W1)).unwrap();
    lab.configure(&target("alpha.w1", W1));
    let mut opener = start(&lab, &server, OPENER);
    wait_for_bridge(&lab, "alpha.w1");
    lab.configure("");
    let gone = || !lab.path("state/bridges/alpha.w1.sock").exists();
    assert!(wait_until(LIMIT, gone));
    assert!(opener.stop().success());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_controller_gets_its_letter_while_its_bridge_opens_a_worker() {
    let (lab, server) = (chief_home(), LanguageServer::start().await);
    // Long enough that a letter waiting behind it cannot arrive within the limit below.
    server.state().opening_takes = Duration::from_secs(8);
    let _sidecar = start(&lab, &server, &format!("{SIDECAR} --opener-requests @/requests"));
    wait_for_bridge(&lab, "chief");
    let title = "alpha｜check｜Flash";
    post_open(&lab, "w1", json!({"title":title, "model":"flash"}));
    sleep(Duration::from_millis(80));
    let begin = Instant::now();
    arrives(&lab, "chief", wake("chief", CHIEF, 1)).await;
    assert!(begin.elapsed() < Duration::from_secs(7), "{:?}", begin.elapsed());
    let opened = answer(&lab, "w1");
    assert!(opened.ok, "{opened:?}");
    assert_eq!(opened.title.as_deref(), Some(title));

    let id = opened.conversation_id.unwrap();
    converse(&lab, &id);
    lab.configure(&(target("chief", CHIEF) + &target("alpha.w1", &id)));
    wait_for_bridge(&lab, "alpha.w1");
    arrives(&lab, "alpha.w1", wake("alpha.w1", &id, 2)).await;
    let archive = json!({
        "action":"archive", "project":"alpha", "name":"w1", "title":title, "conversation_id":id
    });
    post(&lab, "w1-archive", &archive);
    let archived = answer(&lab, "w1-archive");
    assert!(archived.ok && archived.archived == Some(true), "{archived:?}");
    assert!(server.state().conversations[&id].archived);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_fault_of_the_opener_keeps_letters_from_the_controller() {
    let (lab, server) = (chief_home(), LanguageServer::start().await);
    // A request folder that cannot be made, and no language server.
    write(lab.path("file"), "", 0o600);
    let args = format!("{SIDECAR} --opener-requests @/file/requests");
    let mut sidecar = Daemon::spawn(&mut lab.command(&args), &lab.path("log"));
    wait_for_bridge(&lab, "chief");
    arrives(&lab, "chief", wake("chief", CHIEF, 10)).await;
    sidecar.stop();

    fs::rename(lab.path("projects"), lab.path("elsewhere")).unwrap();
    let _sidecar = start(&lab, &server, &format!("{SIDECAR} --opener-requests @/requests"));
    wait_for_bridge(&lab, "chief");
    fs::write(lab.path("requests/broken.json"), "{not valid json").unwrap();
    post_open(&lab, "missing", json!({"folder":lab.path("no-such-folder")}));
    converse(&lab, W1);
    write(lab.path(&format!("broken-{W1}")), "", 0o600);
    assert_eq!(deliver(&lab, "chief", wake("other", W1, 11)).await.kind, DeliveryUncertain);
    assert!(!answer(&lab, "broken").ok);
    assert!(!answer(&lab, "missing").ok);
    arrives(&lab, "chief", wake("chief", CHIEF, 12)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_controller_bridge_frees_its_workers_for_the_next() {
    let (lab, server) = (chief_home(), LanguageServer::start().await);
    converse(&lab, W1);
    lab.configure(&(target("chief", CHIEF) + &target("alpha.w1", W1)));
    // A bridge of the first one that lived on would fail the letter below.
    lab.script("old-agentapi", "#!/bin/sh\nexit 1\n");
    let args = format!("{SIDECAR} --opener-requests @/requests");
    let mut first = start(&lab, &server, &args.replace("@/agentapi", "@/old-agentapi"));
    wait_for_bridge(&lab, "alpha.w1");
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    let gone = || !lab.path("state/bridges/alpha.w1.sock").exists();
    assert!(wait_until(Duration::from_secs(3), gone));
    let _next = start(&lab, &server, &args);
    wait_for_bridge(&lab, "alpha.w1");
    arrives(&lab, "alpha.w1", wake("alpha.w1", W1, 1)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn two_openers_on_one_folder_open_once() {
    let (lab, server) = (chief_home(), LanguageServer::start().await);
    server.state().opening_takes = Duration::from_millis(50);
    let _sidecar = start(&lab, &server, &format!("{SIDECAR} --opener-requests @/requests"));
    let _opener = start(&lab, &server, OPENER);
    wait_for_bridge(&lab, "chief");
    sleep(Duration::from_millis(250));
    open(&lab, "race", json!({"title":"alpha｜race｜Flash", "model":"flash"}));
    sleep(Duration::from_millis(350));
    let calls = server.take_calls();
    assert_eq!(calls.iter().filter(|call| call.is("CreateConversation")).count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bridge_opens_nothing_unless_told_to() {
    let lab = chief_home();
    let folder = ".local/state/project-worker/agy-requests";
    write(lab.path(&format!("{folder}/w1.json")), r#"{"project":"alpha","name":"w1"}"#, 0o600);
    let _sidecar = Daemon::spawn(&mut lab.command(SIDECAR), &lab.path("log"));
    wait_for_bridge(&lab, "chief");
    arrives(&lab, "chief", wake("chief", CHIEF, 20)).await;
    sleep(Duration::from_millis(250));
    assert_eq!(fs::read_dir(lab.path(folder)).unwrap().count(), 1);
}
