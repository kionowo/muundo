//! Go: `s[i].Name()` where `s` is a `commandSorterByName`, declared `type
//! commandSorterByName []*Command`, reaches `Command.Name`; a function whose
//! parameters are grouped (`name, suffix string`) takes two arguments; and a
//! variadic `cmds ...*Command` holds `Command`s for a `range` over it.

use muundo_core::models::CallResolution;

fn reached(report: &muundo_core::models::AnalysisReport, line: u32) -> Vec<String> {
    let mut found: Vec<String> = report
        .call_edges
        .iter()
        .filter(|e| e.line_number == line && e.resolution == Some(CallResolution::InTree))
        .map(|e| e.callee.clone())
        .collect();
    found.sort();
    found
}

#[test]
fn cobra_s_three_shapes() {
    static SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "muundo-go-collection-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("go.mod"), "module p\n\ngo 1.21\n").unwrap();
    std::fs::write(
        dir.join("a.go"),
        "package p\n\
         \n\
         type Command struct{ parent *Command }\n\
         \n\
         func (c *Command) Name() string { return \"\" }\n\
         \n\
         type commandSorterByName []*Command\n\
         \n\
         func (s commandSorterByName) Less(i, j int) bool { return s[i].Name() < s[j].Name() }\n\
         func (s commandSorterByName) Len() int          { return len(s) }\n\
         \n\
         func configEnvVar(name, suffix string) string { return name + suffix }\n\
         \n\
         func use(cmds ...*Command) string {\n\
         \tfor _, x := range cmds {\n\
         \t\tx.Name()\n\
         \t}\n\
         \treturn configEnvVar(\"a\", \"b\")\n\
         }\n",
    )
    .unwrap();
    let report = muundo_core::analyze(&muundo_core::AnalyzeOptions {
        root: dir.clone(),
        ..muundo_core::AnalyzeOptions::default()
    })
    .expect("analysis succeeds");
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        reached(&report, 9),
        vec!["a.go::Command::Name", "a.go::Command::Name"],
        "an element of a named slice"
    );
    assert_eq!(
        reached(&report, 16),
        vec!["a.go::Command::Name"],
        "a variadic's element"
    );
    assert_eq!(
        reached(&report, 18),
        vec!["a.go::configEnvVar"],
        "grouped parameters"
    );
}
