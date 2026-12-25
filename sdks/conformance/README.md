# SDK conformance

One scenario, written once per SDK, run against a live `muundo-server` by
`run.sh`. Each program walks all seven endpoints and fails on the first answer
that is not the expected one:

1. `health` and `info` answer;
2. `analyze` reads the two-file tree `run.sh` writes (`web/page.py` calls
   `db/store.py`);
3. `verify` of that report against the same tree is `verified: true`;
4. `snapshot` stores it under `head`, and reads the whole tree;
5. `query` `search` for `load` finds `db/store.py::load`, with its code; and
   `callers` of `load` names `web/page.py::show`; and `impact` of
   `db/store.py` names both files as the ones to re-check;
6. `architecture` against a declaration forbidding `web -> db` is `violated`,
   with a Mermaid `diagram`;
7. a declaration that cannot be read is refused `400 invalid_declaration`, and
   a wrong key `401 invalid_api_key`, both reaching the SDK's error type.

```sh
cargo build --release -p muundo-server
sdks/conformance/run.sh            # every SDK whose toolchain is installed
sdks/conformance/run.sh python go  # some of them
```

Java needs Jackson on the class path: set `JACKSON_DIR` to a directory holding
`jackson-databind.jar`, `jackson-core.jar` and `jackson-annotations.jar`
(2.17.2, as `java/pom.xml` pins), or have `mvn` on the path.
