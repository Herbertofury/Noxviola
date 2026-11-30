use noxviola_cloak::storage::{
    IndexedDbDatabase, IndexedDbRecord, export_expression, restore_expression, validate_databases,
    validate_encoded, validate_origin_state,
};
use serde_json::{Value, json};

fn origin() -> Value {
    json!({
        "origin":"https://storage.example",
        "localStorage":[{"name":"session","value":"private-auth-token"}],
        "indexedDB":[{
            "name":"firebaseLocalStorageDb","version":3,
            "stores":[{
                "name":"records","autoIncrement":false,"indexes":[],
                "records":[
                    {"key":0,"value":false},
                    {"key":"","value":null},
                    {"key":"empty","value":""}
                ]
            },{
                "name":"empty","autoIncrement":false,"keyPathArray":["group","id"],
                "records":[],"indexes":[{"name":"by-id","keyPath":"id","multiEntry":false,"unique":true}]
            }]
        }]
    })
}

#[test]
fn indexeddb_schema_retains_null_falsy_values_compound_keys_and_empty_stores() {
    let value = origin();
    validate_origin_state(&value).unwrap();
    let databases: Vec<IndexedDbDatabase> =
        serde_json::from_value(value["indexedDB"].clone()).unwrap();
    assert_eq!(
        serde_json::to_value(&databases).unwrap(),
        value["indexedDB"]
    );
    assert_eq!(databases[0].stores[0].records[1].value, Some(Value::Null));
    assert_eq!(databases[0].stores[0].records[1].value_encoded, None);
    assert_eq!(databases[0].stores[0].records[0].key, Some(json!(0)));
    assert!(databases[0].stores[1].records.is_empty());
}

#[test]
fn encoded_values_support_typed_binary_dates_bigint_maps_sets_and_cycles() {
    for value in [
        json!({"d":"2026-11-29T12:00:00.000Z"}),
        json!({"bi":"9007199254740993000001"}),
        json!({"ta":{"k":"ui8","b":"AAH/"}}),
        json!({"ab":{"b":"AAH/"}}),
        json!({"r":{"p":"a+","f":"gi"}}),
        json!({"e":{"n":"TypeError","m":"private-error","s":"private-stack"}}),
        json!({"o":[{"k":"self","v":{"ref":1}},{"k":"map","v":{"m":[{"k":"parent","v":{"ref":1}}],"id":2}},{"k":"set","v":{"s":[{"ref":1}],"id":3}}],"id":1}),
        json!({"a":[{"v":"undefined"},{"v":"null"},{"v":"NaN"},{"v":"-0"},{"v":"Infinity"},{"v":"-Infinity"}],"id":1}),
    ] {
        validate_encoded(&value).unwrap();
        let mut state = origin();
        state["indexedDB"][0]["stores"][0]["records"] = json!([{"key":0,"valueEncoded":value}]);
        validate_origin_state(&state).unwrap();
    }
}

#[test]
fn malformed_tagged_graphs_and_unsupported_tags_fail_before_script_creation() {
    for value in [
        json!({"ref":1}),
        json!({"a":[{"o":[],"id":1}],"id":1}),
        json!({"o":[{"k":"same","v":1},{"k":"same","v":2}],"id":1}),
        json!({"ta":{"k":"ui16","b":"AQ=="}}),
        json!({"ab":{"b":"not-base64"}}),
        json!({"v":"private-invalid-marker"}),
        json!({"bi":"private-invalid-integer"}),
        json!({"fn":"private-binding"}),
        json!({"h":0}),
        json!({"a":[],"id":0}),
        json!({"o":[],"id":1,"unexpected":true}),
        json!({"e":{"n":"Error","m":"private-message","s":"private-stack","cause":"private"}}),
    ] {
        let error = validate_encoded(&value).unwrap_err();
        assert!(!error.to_string().contains("private"));
        let mut state = origin();
        state["indexedDB"][0]["stores"][0]["records"] = json!([{"key":0,"valueEncoded":value}]);
        assert!(restore_expression(&state).is_err());
    }
}

#[test]
fn malformed_store_schema_never_reaches_browser_mutation() {
    for change in 0..9 {
        let mut state = origin();
        let store = &mut state["indexedDB"][0]["stores"][0];
        match change {
            0 => store["records"][0]["valueEncoded"] = json!({"v":"false"}),
            1 => store["records"][0]["keyEncoded"] = json!({"v":"null"}),
            2 => {
                store["records"][0].as_object_mut().unwrap().remove("value");
            }
            3 => {
                store["records"][0].as_object_mut().unwrap().remove("key");
            }
            4 => store["keyPath"] = json!("id"),
            5 => {
                store["autoIncrement"] = json!(true);
                store["keyPathArray"] = json!(["id"]);
            }
            6 => {
                store["indexes"] =
                    json!([{"name":"bad","multiEntry":true,"unique":false,"keyPathArray":["id"]}])
            }
            7 => state["indexedDB"][0]["version"] = json!(0),
            8 => state["indexedDB"][0]["version"] = json!(9_007_199_254_740_992_u64),
            _ => unreachable!(),
        }
        assert!(
            restore_expression(&state).is_err(),
            "invalid schema case {change}"
        );
    }
    let mut duplicated = origin();
    let duplicate = duplicated["indexedDB"][0].clone();
    duplicated["indexedDB"]
        .as_array_mut()
        .unwrap()
        .push(duplicate);
    let databases: Vec<IndexedDbDatabase> =
        serde_json::from_value(duplicated["indexedDB"].clone()).unwrap();
    assert!(validate_databases(&databases).is_err());
}

#[test]
fn missing_indexeddb_and_explicit_empty_databases_are_distinct() {
    let mut preserved = origin();
    preserved.as_object_mut().unwrap().remove("indexedDB");
    validate_origin_state(&preserved).unwrap();
    let mut cleared = preserved.clone();
    cleared["indexedDB"] = json!([]);
    validate_origin_state(&cleared).unwrap();
    assert_ne!(
        restore_expression(&preserved).unwrap(),
        restore_expression(&cleared).unwrap()
    );
    cleared["indexedDB"] = Value::Null;
    assert!(restore_expression(&cleared).is_err());
}

#[test]
fn context_storage_state_preserves_indexeddb_presence_and_rejects_null() {
    use noxviola_cloak::automation::StorageState;
    let mut entry = origin();
    entry.as_object_mut().unwrap().remove("indexedDB");
    let absent: StorageState = serde_json::from_value(json!({"origins":[entry.clone()]})).unwrap();
    assert!(absent.origins[0].indexed_db.is_none());
    assert!(
        serde_json::to_value(&absent).unwrap()["origins"][0]
            .get("indexedDB")
            .is_none()
    );
    entry["indexedDB"] = json!([]);
    let empty: StorageState = serde_json::from_value(json!({"origins":[entry.clone()]})).unwrap();
    assert_eq!(empty.origins[0].indexed_db, Some(Vec::new()));
    assert_eq!(
        serde_json::to_value(empty).unwrap()["origins"][0]["indexedDB"],
        json!([])
    );
    entry["indexedDB"] = Value::Null;
    assert!(serde_json::from_value::<StorageState>(json!({"origins":[entry]})).is_err());
}

#[test]
fn unsupported_state_fields_and_non_origin_urls_fail_without_secret_diagnostics() {
    for url in [
        "https://secret:password@storage.example",
        "https://storage.example/path",
        "file:///private",
        "data:private",
    ] {
        let mut state = origin();
        state["origin"] = json!(url);
        let error = restore_expression(&state).unwrap_err().to_string();
        assert!(!error.contains("password") && !error.contains("private"));
    }
    let mut state = origin();
    state["opfs"] = json!([]);
    assert!(restore_expression(&state).is_err());
    state.as_object_mut().unwrap().remove("opfs");
    state["indexedDB"][0]["stores"][0]["records"][0]["private-unknown"] = json!("private-token");
    let error = restore_expression(&state).unwrap_err();
    assert!(!error.to_string().contains("private"));
}

#[test]
fn record_debug_is_redacted_and_restore_uses_json_parse_for_data_properties() {
    let record: IndexedDbRecord =
        serde_json::from_value(json!({"key":"private-key","value":"private-token"})).unwrap();
    assert!(!format!("{record:?}").contains("private"));
    let mut state = origin();
    state["indexedDB"][0]["stores"][0]["records"] =
        json!([{"key":0,"value":{"__proto__":{"retained":true}}}]);
    let script = restore_expression(&state).unwrap();
    assert!(script.contains("storage.restoreState(JSON.parse("));
    assert!(script.contains("__proto__"));
    assert!(export_expression(false).ends_with("storage.exportState(false); })()"));
    assert!(export_expression(true).ends_with("storage.exportState(true); })()"));
}

#[tokio::test]
#[ignore = "requires NOXVIOLA_TEST_BROWSER; actual integrated IndexedDB/context acceptance"]
async fn real_browser_indexeddb_roundtrip_into_a_fresh_isolated_context() {
    use axum::{Router, response::Html, routing::get};
    use noxviola_cloak::{
        automation::{ContextOptions, StorageState, StorageStateOptions},
        runtime::{LaunchRequest, launch},
    };
    use std::path::PathBuf;
    let executable = std::env::var_os("NOXVIOLA_TEST_BROWSER")
        .map(PathBuf::from)
        .expect("set NOXVIOLA_TEST_BROWSER to the actual browser executable");
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.task/test-storage");
    std::fs::create_dir_all(&root).unwrap();
    let owned = tempfile::tempdir_in(root.canonicalize().unwrap()).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route(
                "/",
                get(|| async { Html("<!doctype html><title>Storage fixture</title>") }),
            ),
        )
        .with_graceful_shutdown(async {
            let _ = stopped.await;
        })
        .await
        .unwrap();
    });
    let mut request = LaunchRequest::new(executable, owned.path().join("sessions"));
    request.options.sandbox = false;
    let browser = launch(request).await.unwrap();
    let source = browser
        .browser()
        .new_context(ContextOptions::default())
        .await
        .unwrap();
    let page = source.new_page().await.unwrap();
    page.goto(&origin).await.unwrap();
    page.evaluate(r#"(async () => {
      localStorage.setItem('token', 'fixture-token');
      document.cookie = 'session=fixture-cookie; path=/; SameSite=Lax';
      const opening = indexedDB.open('firebase-auth', 7);
      opening.onupgradeneeded = () => {
        opening.result.createObjectStore('records');
        const auth = opening.result.createObjectStore('auth', {keyPath:['tenant','id']});
        auth.createIndex('by-id','id',{unique:true});
        opening.result.createObjectStore('empty',{keyPath:'id'});
      };
      const db = await new Promise((resolve,reject) => {opening.onsuccess=()=>resolve(opening.result); opening.onerror=()=>reject(opening.error);});
      try {
        const tx=db.transaction(['records','auth'],'readwrite');
        const done=new Promise((resolve,reject)=>{tx.oncomplete=resolve;tx.onerror=()=>reject(tx.error);tx.onabort=()=>reject(tx.error);});
        const records=tx.objectStore('records');
        records.add(false,0); records.add(null,''); records.add('','empty');
        records.add(new Date('2026-11-29T00:00:00.000Z'),'date');
        records.add(new Uint8Array([0,1,255]),'binary');
        records.add(9007199254740993000001n,'bigint');
        const cycle={map:new Map(),set:new Set()}; cycle.self=cycle;
        cycle.map.set(cycle,'identity'); cycle.set.add(cycle); records.add(cycle,'cycle');
        tx.objectStore('auth').add({tenant:'one',id:'user',token:'fixture'});
        await done;
      } finally {db.close();}
      return true;
    })()"#).await.unwrap();
    let state = source
        .storage_state_with_options(StorageStateOptions { indexed_db: true })
        .await
        .unwrap();
    let saved = state
        .origins
        .iter()
        .find(|state| state.origin == origin)
        .expect("captured source origin");
    let databases = saved.indexed_db.as_ref().expect("opt-in IndexedDB state");
    assert_eq!(databases[0].version, 7);
    assert!(
        databases[0]
            .stores
            .iter()
            .any(|store| store.name == "empty" && store.records.is_empty())
    );
    let path = owned.path().join("storage.json");
    state.write(&path).await.unwrap();
    let loaded = StorageState::read(&path).await.unwrap();
    assert_eq!(loaded, state);
    let target = browser
        .browser()
        .new_context(ContextOptions {
            storage_state: Some(loaded),
            ..Default::default()
        })
        .await
        .unwrap();
    let restored = target.new_page().await.unwrap();
    restored.goto(&origin).await.unwrap();
    let checked = restored.evaluate(r#"(async () => {
      const opening=indexedDB.open('firebase-auth');
      const db=await new Promise((resolve,reject)=>{opening.onsuccess=()=>resolve(opening.result);opening.onerror=()=>reject(opening.error);});
      try {
        const tx=db.transaction(['records','auth','empty'],'readonly');
        const done=new Promise((resolve,reject)=>{tx.oncomplete=resolve;tx.onerror=()=>reject(tx.error);tx.onabort=()=>reject(tx.error);});
        const get=request=>new Promise((resolve,reject)=>{request.onsuccess=()=>resolve(request.result);request.onerror=()=>reject(request.error);});
        const records=tx.objectStore('records'),auth=tx.objectStore('auth');
        const [zero,nul,empty,date,binary,bigint,cycle,count]=await Promise.all([
          get(records.get(0)),get(records.get('')),get(records.get('empty')),get(records.get('date')),
          get(records.get('binary')),get(records.get('bigint')),get(records.get('cycle')),get(tx.objectStore('empty').count())
        ]);
        const result={zero:zero===false,nullValue:nul===null,empty:empty==='',
          date:date.toISOString(),binary:binary instanceof Uint8Array && binary.join(','),
          bigint:String(bigint),cycle:cycle.self===cycle && cycle.map.get(cycle)==='identity' && cycle.set.has(cycle),
          keyPath:auth.keyPath,unique:auth.index('by-id').unique,emptyCount:count,
          local:localStorage.getItem('token'),cookie:document.cookie.includes('session=fixture-cookie')};
        await done; return result;
      } finally {db.close();}
    })()"#).await.unwrap();
    assert_eq!(
        checked,
        json!({
            "zero":true,"nullValue":true,"empty":true,"date":"2026-11-29T00:00:00.000Z",
            "binary":"0,1,255","bigint":"9007199254740993000001","cycle":true,
            "keyPath":["tenant","id"],"unique":true,"emptyCount":0,
            "local":"fixture-token","cookie":true
        })
    );
    restored
        .evaluate("localStorage.setItem('token','changed')")
        .await
        .unwrap();
    assert_eq!(
        page.evaluate("localStorage.getItem('token')")
            .await
            .unwrap(),
        "fixture-token"
    );
    target.close().await.unwrap();
    source.close().await.unwrap();
    let receipt = browser.close_with_report().await.unwrap();
    assert!(
        receipt.exited_successfully && !receipt.forced && receipt.temporary_profile_removed,
        "{receipt:?}"
    );
    stop.send(()).unwrap();
    server.await.unwrap();
}
