//! What labels cost a program that derives much from a few host values: the same program with value labels off,
//! with them on and the host's values plain, with them on and the host's values labeled, and labeled with a hook on
//! derivations that picks none of their labels (`unpicked`) or all of them and allows each (`derived`). One run per
//! process, for callgrind: `psychoscript-bench --features labels --example labels_bench -- off|on|labeled|unpicked|derived`.

use psychoscript::{HostFunction, HostValue, Labels, Runtime};

const PROGRAM: &str = r#"
const bucket = output("bucket.arn")
const port = output("db.port")
const items = []
for (let i = 0; i < 20000; i++) {
  const name = `${bucket}/objects/${i}`
  items.push({ name, size: port + i, tags: [name.toUpperCase(), String(i)] })
}
const text = JSON.stringify(items.slice(0, 200))
return take(text.length + items.length)
"#;

fn main() {
    let mode = std::env::args().nth(1).unwrap_or_default();
    let labeled = matches!(mode.as_str(), "labeled" | "unpicked" | "derived");
    let output = move |args: Vec<HostValue>, _: &psychoscript::Call| {
        let name = args
            .first()
            .and_then(HostValue::as_str)
            .unwrap_or_default()
            .to_owned();
        let value = match name.as_str() {
            "db.port" => HostValue::from(5432.0),
            _ => HostValue::from(format!("arn:aws:s3:::{name}")),
        };
        match labeled {
            true => value.labeled(Labels::new([format!("from:{name}")])),
            false => value,
        }
    };
    let runtime = Runtime::make().globals(move |_| {
        [
            ("output", HostFunction::new(output)),
            (
                "take",
                HostFunction::new(|args, _| args.into_iter().next().unwrap_or_default()),
            ),
        ]
    });
    let runtime = match mode.as_str() {
        "off" => runtime,
        "on" | "labeled" => runtime.labels(|_| Ok(psychoscript::Verdict::Allow)),
        "unpicked" | "derived" => {
            let all = mode == "derived";
            runtime
                .labels(|_| Ok(psychoscript::Verdict::Allow))
                .derivations(move |_| all, |_| Ok(psychoscript::Derived::Allow))
        }
        other => panic!("usage: labels_bench off|on|labeled|unpicked|derived (got {other:?})"),
    };
    let out = runtime.execute(PROGRAM);
    let value = out.json().unwrap_or_else(|d| panic!("{d:?}"));
    println!("{mode}: {value}");
}
