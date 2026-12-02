use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use sudo_pop::agent::Identity;
use zbus::wire::OwnedVariant;
use zbus::{Connection, OwnedObjectPath, Proxy, connection, interface};

const LOGIND: &str = "org.freedesktop.login1";
const POLKIT: &str = "org.freedesktop.PolicyKit1";
const AGENT: &str = "org.freedesktop.PolicyKit1.AuthenticationAgent";
const PATH: &str = "/org/minsoft1115/sudo_pop/AuthenticationAgent";
const SESSION_PATH: &str = "/org/freedesktop/login1/session/test";

struct ManagedChild(Child);

impl Drop for ManagedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct BusDir(PathBuf);

impl BusDir {
    fn new() -> Self {
        let path = PathBuf::from(format!("/tmp/sudo-pop-private-bus-{}", std::process::id()));
        fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }

    fn start(&self) -> ManagedChild {
        let config = self.0.join("bus.conf");
        let listener = self.0.join("bus.sock");
        fs::write(
            &config,
            format!(
                r#"<busconfig>
                  <type>session</type>
                  <listen>unix:path={}</listen>
                  <auth>EXTERNAL</auth>
                  <policy context="default">
                    <allow own="*"/>
                    <allow send_destination="*"/>
                    <allow receive_sender="*"/>
                  </policy>
                </busconfig>"#,
                listener.display()
            ),
        )
        .unwrap();
        ManagedChild(
            Command::new("dbus-daemon")
                .arg(format!("--config-file={}", config.display()))
                .args(["--nofork", "--print-address=1"])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }
}

impl Drop for BusDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Default, Clone)]
struct Authority(Arc<Mutex<Vec<String>>>);

#[interface(name = "org.freedesktop.PolicyKit1.Authority")]
impl Authority {
    fn register_authentication_agent(
        &self,
        #[zbus(header)] header: zbus::message::Header<'_>,
        subject: (String, HashMap<String, OwnedVariant>),
        locale: String,
        path: String,
    ) {
        assert_eq!(subject.0, "unix-session");
        let session = String::try_from(subject.1["session-id"].try_clone().unwrap()).unwrap();
        assert_eq!(session, "private-test-session");
        assert_eq!(locale, "C");
        assert_eq!(path, PATH);
        self.0
            .lock()
            .unwrap()
            .push(header.sender().unwrap().to_string());
    }
}

struct Logind;

#[interface(name = "org.freedesktop.login1.Manager")]
impl Logind {
    #[zbus(name = "GetSessionByPID")]
    fn get_session_by_pid(&self, pid: u32) -> OwnedObjectPath {
        assert_ne!(pid, 0);
        OwnedObjectPath::try_from(SESSION_PATH).unwrap()
    }
}

struct Session;

#[interface(name = "org.freedesktop.login1.Session")]
impl Session {
    #[zbus(property)]
    fn id(&self) -> &str {
        "private-test-session"
    }
}

async fn authority(address: &str, mock: Authority) -> Connection {
    connection::Builder::address(address)
        .name(POLKIT)
        .serve_at("/org/freedesktop/PolicyKit1/Authority", mock)
        .build()
        .await
        .unwrap()
}

async fn registered(mock: &Authority, agent: &mut Child) -> String {
    for _ in 0..100 {
        if let Some(sender) = mock.0.lock().unwrap().first() {
            return sender.clone();
        }
        assert!(agent.try_wait().unwrap().is_none(), "agent exited early");
        async_io::Timer::after(Duration::from_millis(50)).await;
    }
    panic!("agent did not register");
}

async fn call_agent(authority: &Connection, sender: &str) {
    let proxy = Proxy::new(authority, sender, PATH, AGENT).await.unwrap();
    // Use the ordinary method and reply signatures. Empty identities ensure
    // that Begin can never start an authentication child.
    proxy
        .call::<_, _, ()>("CancelAuthentication", &("private-test-cookie",))
        .await
        .unwrap();
    let result: zbus::Result<()> = proxy
        .call(
            "BeginAuthentication",
            &(
                "org.example.test",
                "Private test",
                "",
                HashMap::<&str, &str>::new(),
                "private-test-cookie",
                Vec::<Identity>::new(),
            ),
        )
        .await;
    assert!(
        matches!(result, Err(zbus::Error::FDO(ref error))
            if matches!(error.as_ref(), zbus::fdo::Error::Failed(message) if message == "no usable identity")),
        "{result:?}"
    );
}

#[test]
#[ignore = "requires dbus-daemon and permission to bind a private Unix socket"]
fn actual_agent_registers_and_handles_polkit_owner_replacement() {
    let directory = BusDir::new();
    let mut dbus = directory.start();
    let mut address = String::new();
    BufReader::new(dbus.0.stdout.take().unwrap())
        .read_line(&mut address)
        .unwrap();
    let address = address.trim();
    assert!(address.starts_with("unix:"), "private daemon did not start");

    async_io::block_on(futures_lite::future::or(
        async {
            let _logind = connection::Builder::address(address)
                .name(LOGIND)
                .serve_at("/org/freedesktop/login1", Logind)
                .serve_at(SESSION_PATH, Session)
                .build()
                .await
                .unwrap();

            let first_mock = Authority::default();
            let first = authority(address, first_mock.clone()).await;
            let mut agent = ManagedChild(
                Command::new(env!("CARGO_BIN_EXE_sudo-pop"))
                    .arg("--agent")
                    .env("DBUS_SYSTEM_BUS_ADDRESS", address)
                    .env_remove("DBUS_SESSION_BUS_ADDRESS")
                    .env_remove("XDG_SESSION_ID")
                    .env_remove("SUDO_POP_SPIKE_ONCE")
                    .env("LANG", "C")
                    .spawn()
                    .unwrap(),
            );
            let agent_bus_name = registered(&first_mock, &mut agent.0).await;
            call_agent(&first, &agent_bus_name).await;

            assert!(first.release_name(POLKIT).await.unwrap());
            let second_mock = Authority::default();
            let second = authority(address, second_mock.clone()).await;
            assert_ne!(first.unique_name(), second.unique_name());
            assert_eq!(registered(&second_mock, &mut agent.0).await, agent_bus_name);
            call_agent(&second, &agent_bus_name).await;
            assert_eq!(first_mock.0.lock().unwrap().len(), 1);
            assert_eq!(second_mock.0.lock().unwrap().len(), 1);
        },
        async {
            async_io::Timer::after(Duration::from_secs(10)).await;
            panic!("private bus test timed out");
        },
    ));
}
