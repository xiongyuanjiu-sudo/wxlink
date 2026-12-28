//! 子进程只写合成计数，不启动业务服务，不调用模型或发送消息。
use std::{env, fs, process::Command};
use wxlink_state::{quota, ratelimit};

const WRITERS: usize = 4;
const EVENTS: usize = 40;

#[test]
fn shared_counters() {
    if let Ok(id) = env::var("WXLINK_COUNTER_TEST_WRITER") {
        assert_eq!(env::temp_dir(), env::current_dir().unwrap());
        let cfg = quota::QuotaConfig::default();
        for _ in 0..EVENTS {
            quota::consume(&cfg, 1, 1);
            ratelimit::record_sent(&id);
        }
        return;
    }

    let dir = env::temp_dir().join(format!("wxlink-counter-test-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let children: Vec<_> = (0..WRITERS)
        .map(|i| {
            Command::new(env::current_exe().unwrap())
                .current_dir(&dir)
                .args(["--exact", "shared_counters"])
                .env("TEMP", &dir)
                .env("TMP", &dir)
                .env("TMPDIR", &dir)
                .env("WXLINK_COUNTER_TEST_WRITER", format!("fixture-{i}"))
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut child in children {
        assert!(child.wait().unwrap().success());
    }
    let read = |name: &str| {
        serde_json::from_slice::<serde_json::Value>(&fs::read(dir.join(name)).unwrap()).unwrap()
    };
    let quota = read("wxlink-llm-quota.json");
    let rate = read("wxlink-ratelimit.json");
    assert_eq!(quota["calls_today"], WRITERS * EVENTS);
    assert_eq!(rate["global"].as_array().unwrap().len(), WRITERS * EVENTS);
    for i in 0..WRITERS {
        assert_eq!(
            rate["per_target"][format!("fixture-{i}")]
                .as_array()
                .unwrap()
                .len(),
            EVENTS
        );
    }
    // 上方断言覆盖 legacy %TEMP% 镜像；这里补验持久 canonical 主本同样收敛到 160。
    let canon_quota: serde_json::Value =
        serde_json::from_slice(&fs::read(wxlink_paths::quota_file()).unwrap()).unwrap();
    let canon_rate: serde_json::Value =
        serde_json::from_slice(&fs::read(wxlink_paths::rate_state_file()).unwrap()).unwrap();
    assert_eq!(canon_quota["calls_today"], WRITERS * EVENTS);
    assert_eq!(
        canon_rate["global"].as_array().unwrap().len(),
        WRITERS * EVENTS
    );
    fs::remove_dir_all(dir).unwrap();
}
