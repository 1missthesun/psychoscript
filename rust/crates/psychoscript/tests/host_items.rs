//! Host-items objects (\`HostCtx::host_items\`): keys an object and its prototypes lack are the host's, so a host can
//! give keyed and indexed access to its collections (\`items["name"]\`, \`items[0]\`) without a \`Proxy\`.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use psychoscript::{
    CompiledModule, Extension, HostFunction, HostValue, ProgramOptions, Run, RunOutcome, Runtime,
    Val, from_bytes, to_bytes,
};
use serde_json::json;

/// \`make(proto)\`: a host-items object over the host's map of names, read and written by key; a missing name reads as
/// undefined. Writes are recorded.
fn runtime(writes: Arc<Mutex<Vec<String>>>) -> Runtime {
    Runtime::make().globals(move |_| {
        let writes = writes.clone();
        let get = HostFunction::direct(|ctx, args| {
            let key = ctx
                .text(args.get(0))
                .map(|k| k.into_owned())
                .unwrap_or_default();
            Ok(match key.as_str() {
                "Cube" => ctx.string("the cube"),
                "stack" => ctx.string("the stack"),
                "0" => ctx.string("first"),
                "-1" => ctx.string("last"),
                _ => Val::undefined(),
            })
        });
        let set = HostFunction::direct(move |ctx, args| {
            let key = ctx
                .text(args.get(0))
                .map(|k| k.into_owned())
                .unwrap_or_default();
            let value = ctx
                .text(args.get(1))
                .map(|v| v.into_owned())
                .unwrap_or_default();
            writes.lock().unwrap().push(format!("{key}={value}"));
            Ok(Val::undefined())
        });
        let make = HostFunction::direct(|ctx, args| {
            let (proto, get, set) = (args.get(0), args.get(1), args.get(2));
            ctx.host_items(proto, get, set)
        });
        let make4 = HostFunction::direct(|ctx, args| {
            ctx.host_items_with_delete(args.get(0), args.get(1), args.get(2), args.get(3))
        });
        [
            ("get", psychoscript::HostValue::Function(get)),
            ("set", psychoscript::HostValue::Function(set)),
            ("make", psychoscript::HostValue::Function(make)),
            ("make4", psychoscript::HostValue::Function(make4)),
        ]
    })
}

fn result(rt: &Runtime, code: &str) -> serde_json::Value {
    let outcome = rt.execute(code);
    outcome
        .json()
        .unwrap_or_else(|e| panic!("{code}: {}", e.message_lossy()))
}

#[test]
fn missing_keys_are_the_hosts() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const proto = { get length() { return 2 }, name: "items", [Symbol.iterator]: function* () { yield 1 } };
        const items = make(proto, get, undefined);
        items.own = "mine";
        return [items["Cube"], items.Cube, items[0], items[-1], items["nope"], items.length, items.name, items.own,
                [...items], typeof items, items[Symbol.toStringTag], JSON.stringify(items), Object.keys(items),
                "Cube" in items];"#,
    );
    assert_eq!(
        out,
        json!([
            "the cube",
            "the cube",
            "first",
            "last",
            null,
            2,
            "items",
            "mine",
            [1],
            "object",
            null,
            "{\"own\":\"mine\"}",
            ["own"],
            false
        ])
    );
}

#[test]
fn writes_of_missing_keys_go_to_the_host() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let rt = runtime(writes.clone());
    let out = result(
        &rt,
        r#"const proto = { set level(v) { this.seen = v } };
        const items = make(proto, get, set);
        items["Cube"] = "a"; items[3] = "b"; items.level = "c";
        const plain = make(null, get, undefined);
        plain.x = 1;
        return [items.seen, Object.keys(items), plain.x];"#,
    );
    // The setter's own write of `seen`, a key the object lacks, is the host's too.
    assert_eq!(out, json!([null, [], 1]));
    assert_eq!(*writes.lock().unwrap(), ["Cube=a", "3=b", "seen=c"]);
}

#[test]
fn host_items_needs_a_function_and_an_object_prototype() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const fail = (f) => { try { f(); return "no error" } catch (e) { return e.message } };
        return [fail(() => make(1, get)), fail(() => make(null, 2))];"#,
    );
    assert_eq!(
        out,
        json!([
            "host_items: the prototype must be an object or null",
            "host_items: get must be a function"
        ])
    );
}

/// A run suspended while it holds a host-items object resumes with the object and its hooks.
#[test]
fn host_items_survive_suspend_and_resume() {
    let rt = runtime(Arc::default());
    let code = r#"const items = make({}, get, set);
        let n = 0;
        for (let i = 0; i < 5e7; i++) n += i % 3;
        return [items["Cube"], n > 0];"#;
    let program = rt.program(code, &ProgramOptions::new());
    let suspender = program.suspender();
    let outcome = std::thread::scope(|s| {
        s.spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let mut res = suspender.suspend(None);
            while matches!(&res, Err(e) if !e.running.is_empty()) {
                std::thread::sleep(Duration::from_millis(1));
                res = suspender.suspend(None);
            }
        });
        program.run_resumable().expect("resumable")
    });
    let RunOutcome::Suspended(suspended) = outcome else {
        panic!("the run ended before the suspend")
    };
    let bytes = to_bytes(&suspended.state);
    let resumed = rt
        .resume(&from_bytes(&bytes).expect("from bytes"))
        .expect("resume");
    let RunOutcome::Done(done) = resumed.run_resumable().expect("resumed run") else {
        panic!("suspended again")
    };
    assert_eq!(done.json().expect("result"), json!(["the cube", true]));
}

#[test]
fn stack_key_hits_host_hook_and_replacer_stringify_keeps_own_props() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const items = make({}, get, undefined);
        items.own = "mine";
        const withProtoStack = make({ stack: "proto-stack" }, get, undefined);
        return [
            items.stack,
            items["stack"],
            withProtoStack.stack,
            JSON.stringify(items, (k, v) => v),
            JSON.stringify(items, ["own"]),
        ];"#,
    );
    assert_eq!(
        out,
        json!([
            "the stack",
            "the stack",
            "proto-stack",
            r#"{"own":"mine"}"#,
            r#"{"own":"mine"}"#
        ])
    );
}

#[test]
fn hook_reading_getters_does_not_corrupt_outer_op_access() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const target = { get boom() { return "WRONG"; } };
        const items = make({}, (k) => k + ":" + Object.values(target)[0], (k, v) => {
            Object.values(target);
        });
        const a = items.hello;
        const b = items["world"];
        items.written = 123;
        return [a, b, items.written];"#,
    );
    assert_eq!(out, json!(["hello:WRONG", "world:WRONG", "written:WRONG"]));
}

#[test]
fn circular_checks_walk_own_props_and_allow_set_hook_writes() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let rt = runtime(writes.clone());
    let out = result(
        &rt,
        r#"const plain = make({}, get, undefined);
        const a = {};
        plain.a = a;
        let circularErr = "";
        try {
            a.plain = plain;
        } catch (e) {
            circularErr = e.message;
        }
        const hooked = make({}, get, set);
        hooked.self = hooked;
        return [circularErr.includes("circular"), Object.keys(hooked)];"#,
    );
    assert_eq!(out, json!([true, []]));
    assert_eq!(writes.lock().unwrap().len(), 1);
}

#[test]
fn ic_never_bypasses_host_items_as_receiver_or_prototype() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let rt = runtime(writes.clone());
    let out = result(
        &rt,
        r#"const plain = { Cube: "plain-cube" };
        const items = make({}, get, set);
        const read = (o) => o.Cube;
        const write = (o, v) => { o.Cube = v; };
        const seen = [];
        for (let i = 0; i < 6; i++) {
            const target = i % 2 === 0 ? plain : items;
            seen.push(read(target));
            write(target, "v" + i);
        }
        const itemsNoSet = make({}, get, undefined);
        itemsNoSet.own = "h";
        const childPlain = Object.create({ own: "p" });
        const childItems = Object.create(itemsNoSet);
        const readOwn = (o) => o.own;
        const protoSeen = [];
        for (let i = 0; i < 6; i++) {
            protoSeen.push(readOwn(i % 2 === 0 ? childPlain : childItems));
        }
        return [seen, protoSeen];"#,
    );
    assert_eq!(
        out,
        json!([
            ["plain-cube", "the cube", "v0", "the cube", "v2", "the cube"],
            ["p", "h", "p", "h", "p", "h"]
        ])
    );
    assert_eq!(*writes.lock().unwrap(), ["Cube=v1", "Cube=v3", "Cube=v5"]);
}

#[test]
fn host_items_works_in_cached_boot_image_and_format_val() {
    struct BootExt(CompiledModule);
    impl Extension for BootExt {
        fn globals(&self, _: &Run) -> Vec<(String, HostValue)> {
            let get = HostFunction::direct(|ctx, args| {
                let key = ctx
                    .text(args.get(0))
                    .map(|k| k.into_owned())
                    .unwrap_or_default();
                Ok(if key == "Cube" {
                    ctx.string("boot-cube")
                } else {
                    Val::undefined()
                })
            });
            let make = HostFunction::direct(|ctx, args| {
                ctx.host_items(args.get(0), args.get(1), args.get(2))
            });
            let fmt =
                HostFunction::direct(|ctx, args| Ok(ctx.string(&ctx.format_val(args.get(0)))));
            vec![
                ("get".into(), HostValue::Function(get)),
                ("make".into(), HostValue::Function(make)),
                ("fmt".into(), HostValue::Function(fmt)),
            ]
        }
        fn boot_modules(&self) -> Vec<CompiledModule> {
            vec![self.0.clone()]
        }
    }

    let boot_mod = Runtime::make()
        .compile_module(
            r#"function makeBootItems() {
                const items = make({}, get, undefined);
                items.tag = "ok";
                return items;
            }
            return { makeBootItems };"#,
            "boot.js",
        )
        .expect("compile boot module");
    let rt = Runtime::make().extension(BootExt(boot_mod));
    for _ in 0..2 {
        let out = result(
            &rt,
            r#"const items = makeBootItems();
               console.table([items]);
               return [items.Cube, items.tag, fmt(items)];"#,
        );
        assert_eq!(out, json!(["boot-cube", "ok", r#"{ tag: "ok" }"#]));
    }
}

/// A `delete` hook takes every form of missing-key delete with the object as `this` and the key's text, and the
/// key is gone on the next read.
#[test]
fn delete_hook_handles_every_delete_form() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const data = { a: "A", b: "B", c: "C" };
        const calls = [];
        let items;
        const get = (k) => data[k];
        const del = function (k) {
            if (this !== items) throw new Error("wrong this");
            calls.push(typeof k + ":" + k);
            return delete data[k];
        };
        items = make4({}, get, undefined, del);
        const dynamic = "b";
        const keyed = { toString() { return "c"; } };
        const out = [delete items['a'], delete items.b, delete items[dynamic], delete items[keyed]];
        return [out, items['a'], items.b, items[dynamic], calls, Object.keys(data)];"#,
    );
    assert_eq!(
        out,
        json!([
            [true, true, true, true],
            null,
            null,
            null,
            ["string:a", "string:b", "string:b", "string:c"],
            []
        ])
    );
}

/// An error the `delete` hook throws propagates as itself.
#[test]
fn delete_hook_errors_propagate() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"let items;
        const del = function (k) { throw new Error("no " + k); };
        items = make4({}, () => undefined, undefined, del);
        try {
            delete items['missing'];
            return "no error";
        } catch (e) {
            return [e instanceof Error, e.constructor.name, e.message];
        }"#,
    );
    assert_eq!(out, json!([true, "Error", "no missing"]));
}

/// A truthy `delete` hook result deletes the key; a falsy one throws `TypeError`.
#[test]
fn delete_hook_result_must_be_truthy() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"let verdict = true;
        const items = make4({}, () => "host", undefined, () => verdict);
        const attempt = (v) => {
            verdict = v;
            try {
                return [delete items['k'], "no error"];
            } catch (e) {
                return [e.constructor.name, e.message];
            }
        };
        return [attempt(false), attempt(0), attempt(""), attempt(undefined),
                attempt(null), attempt(NaN), attempt(true), attempt(1), attempt("ok"), attempt({})];"#,
    );
    assert_eq!(
        out,
        json!([
            ["TypeError", "Cannot delete property 'k'."],
            ["TypeError", "Cannot delete property 'k'."],
            ["TypeError", "Cannot delete property 'k'."],
            ["TypeError", "Cannot delete property 'k'."],
            ["TypeError", "Cannot delete property 'k'."],
            ["TypeError", "Cannot delete property 'k'."],
            [true, "no error"],
            [true, "no error"],
            [true, "no error"],
            [true, "no error"]
        ])
    );
}

/// Without a `delete` hook, a missing non-symbol key fails deletion; own properties, symbol keys and inherited
/// keys still delete normally, and a non-configurable own property still throws.
#[test]
fn missing_keys_without_a_delete_hook_fail_deletion() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const get = () => undefined;
        const objs = [make({}, get, undefined), make4({}, get, undefined, undefined), make4({}, get, undefined, null)];
        const attempts = [];
        for (const ob of objs) {
            for (const attempt of [() => delete ob['k'], () => delete ob.k]) {
                try {
                    attempt();
                    attempts.push("no error");
                } catch (e) {
                    attempts.push(e.constructor.name + ":" + e.message);
                }
            }
        }
        const ob = objs[0];
        ob.own = 1;
        const own = [delete ob.own, ob.own];
        ob[Symbol.toStringTag] = 2;
        const symbol = [delete ob[Symbol.toStringTag], ob[Symbol.toStringTag]];
        const wellKnown = delete ob[Symbol.iterator];
        Object.defineProperty(ob, "fixed", { value: 1, configurable: false });
        let fixed;
        try {
            delete ob.fixed;
        } catch (e) {
            fixed = e.constructor.name + ":" + e.message;
        }
        const inherited = delete make({ inherited: "p" }, get, undefined).inherited;
        return [attempts, own, symbol, wellKnown, fixed, inherited];"#,
    );
    let failed = "TypeError:Cannot delete property 'k'.";
    assert_eq!(
        out,
        json!([
            [failed, failed, failed, failed, failed, failed],
            [true, null],
            [true, null],
            true,
            "TypeError:Cannot delete property 'fixed'.",
            true
        ])
    );
}

#[test]
fn host_items_with_delete_validates_its_arguments() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const fail = (f) => {
            try { f(); return "no error"; } catch (e) { return e.constructor.name + ":" + e.message; }
        };
        const get = () => 1;
        const ok = (() => { make4({}, get, null, null); make4(null, get, undefined, undefined); return "ok"; })();
        return [
            fail(() => make4({}, get, undefined, 42)),
            fail(() => make4({}, get, undefined, {})),
            fail(() => make4({}, get, undefined, "delete")),
            fail(() => make4({}, get, 42, undefined)),
            fail(() => make4({}, 2, undefined, undefined)),
            fail(() => make4(1, get)),
            ok
        ];"#,
    );
    assert_eq!(
        out,
        json!([
            "TypeError:host_items: delete must be a function",
            "TypeError:host_items: delete must be a function",
            "TypeError:host_items: delete must be a function",
            "TypeError:host_items: set must be a function",
            "Error:host_items: get must be a function",
            "Error:host_items: the prototype must be an object or null",
            "ok"
        ])
    );
}

#[test]
fn delete_hook_reading_getters_does_not_corrupt_outer_op_access() {
    let rt = runtime(Arc::default());
    let out = result(
        &rt,
        r#"const target = { get boom() { return "WRONG"; } };
        const items = make4({}, (k) => k + ":" + Object.values(target)[0], undefined, (k) => {
            Object.values(target);
            return true;
        });
        const a = items.hello;
        const b = items["world"];
        const deleted = delete items['gone'];
        return [a, b, deleted, items.after];"#,
    );
    assert_eq!(
        out,
        json!(["hello:WRONG", "world:WRONG", true, "after:WRONG"])
    );
}

/// A session keeps its host-items object and its `delete` hook across `save` / `restore_session`, and still deletes
/// after the restore.
#[test]
fn delete_hook_survives_session_save_and_restore() {
    let rt = runtime(Arc::default());
    let (mut session, _) = rt.session(
        r#"const data = { k: "v" };
        const items = make4({}, (k) => data[k], undefined, function (k) {
            if (this !== items) throw new Error("wrong this");
            return delete data[k];
        });
        return {
            read: () => [items.k, items['k']],
            removeElem: () => {
                const r = delete items['k'];
                return [r, items.k];
            },
            removeDot: () => delete items.k,
        };"#,
        &ProgramOptions::new(),
    );
    let call = |s: &mut psychoscript::Session, name: &str| s.call(name, &[]).json().unwrap();
    assert_eq!(call(&mut session, "read"), json!(["v", "v"]));
    let bytes = to_bytes(&session.save().expect("save"));
    assert_eq!(call(&mut session, "removeElem"), json!([true, null]));
    let mut restored = rt
        .restore_session(&from_bytes(&bytes).expect("from bytes"))
        .expect("restore");
    assert_eq!(call(&mut restored, "read"), json!(["v", "v"]));
    assert_eq!(call(&mut restored, "removeDot"), json!(true));
    assert_eq!(call(&mut restored, "read"), json!([null, null]));
}

/// A suspended run that holds a host-items object with a `delete` hook resumes and deletes.
#[test]
fn delete_hook_survives_suspend_and_resume() {
    let rt = runtime(Arc::default());
    let code = r#"const data = { k: "v" };
        const items = make4({}, (k) => data[k], undefined, (k) => delete data[k]);
        let n = 0;
        for (let i = 0; i < 5e7; i++) n += i % 3;
        const before = items.k;
        const deleted = delete items['k'];
        return [before, deleted, items.k];"#;
    let program = rt.program(code, &ProgramOptions::new());
    let suspender = program.suspender();
    let outcome = std::thread::scope(|s| {
        s.spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            let mut res = suspender.suspend(None);
            while matches!(&res, Err(e) if !e.running.is_empty()) {
                std::thread::sleep(Duration::from_millis(1));
                res = suspender.suspend(None);
            }
        });
        program.run_resumable().expect("resumable")
    });
    let RunOutcome::Suspended(suspended) = outcome else {
        panic!("the run ended before the suspend")
    };
    let bytes = to_bytes(&suspended.state);
    let resumed = rt
        .resume(&from_bytes(&bytes).expect("from bytes"))
        .expect("resume");
    let RunOutcome::Done(done) = resumed.run_resumable().expect("resumed run") else {
        panic!("suspended again")
    };
    assert_eq!(done.json().expect("result"), json!(["v", true, null]));
}

#[test]
fn host_items_with_delete_works_in_cached_boot_image() {
    struct BootExt(CompiledModule);
    impl Extension for BootExt {
        fn globals(&self, _: &Run) -> Vec<(String, HostValue)> {
            let make4 = HostFunction::direct(|ctx, args| {
                ctx.host_items_with_delete(args.get(0), args.get(1), args.get(2), args.get(3))
            });
            vec![("make4".into(), HostValue::Function(make4))]
        }
        fn boot_modules(&self) -> Vec<CompiledModule> {
            vec![self.0.clone()]
        }
    }

    let boot_mod = Runtime::make()
        .compile_module(
            r#"function makeBootItems() {
                const data = { k: "v", keep: "yes" };
                const get = (k) => data[k];
                const del = function (k) { return delete data[k]; };
                return make4({}, get, undefined, del);
            }
            return { makeBootItems };"#,
            "boot-delete.js",
        )
        .expect("compile boot module");
    let rt = Runtime::make().extension(BootExt(boot_mod));
    for _ in 0..2 {
        let out = result(
            &rt,
            r#"const items = makeBootItems();
               return [items.k, delete items.k, items.k, items.keep, delete items['keep'], items.keep];"#,
        );
        assert_eq!(out, json!(["v", true, null, "yes", true, null]));
    }
}
