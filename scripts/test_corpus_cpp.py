#!/usr/bin/env python3
"""Which C++ calls the source writes, read off the compiler's own names.

A call clang compiles and no reader of the line could point at — a destructor
at `}`, the conversion that builds a `Slice` from a string, the `Compare` that
`ASSERT_EQ` expands to — is set aside. These cases pin the name the demangled
symbol gives and whether a line writes it.

Run: python3 scripts/test_corpus_cpp.py
"""
import json
import os
import sys
import tempfile

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import corpus_cpp as cpp  # noqa: E402  (the path is set just above)
import corpus_protocol as protocol  # noqa: E402


def test_the_last_name_drops_scopes_templates_and_arguments():
    assert cpp.the_last_name("leveldb::Slice::Slice(char const*)") == "Slice"
    assert cpp.the_last_name(
        "testing::internal::EqHelper::Compare<int, int>(char const*, int const&)") == "Compare"
    assert cpp.the_last_name("leveldb::Status::~Status()") == "~Status"
    assert cpp.the_last_name("auto fmt::v11::format_to<char>(int)") == "format_to"


def test_the_abi_tag_is_not_part_of_the_name():
    """`ToString[abi:cxx11]` is written `ToString`: kept, the tag set aside
    every call to a function returning a `std::string` as unwritten."""
    assert cpp.the_last_name("leveldb::Status::ToString[abi:cxx11]() const") == "ToString"
    assert cpp.the_last_name(
        "std::__cxx11::basic_string<char, std::char_traits<char>, std::allocator<char> > "
        "fmt::v11::vformat[abi:cxx11](fmt::v11::basic_string_view<char>)") == "vformat"
    assert cpp.a_line_names("s = status.ToString();",
                            cpp.the_last_name("leveldb::Status::ToString[abi:cxx11]() const"))


def test_an_operator_keeps_its_symbol_and_a_conversion_its_type():
    assert cpp.the_last_name(
        "testing::Message& testing::Message::operator<< <char [4]>(char const (&) [4])"
    ) == "operator<<"
    assert cpp.the_last_name("testing::AssertionResult::operator bool() const") == "operator bool"
    assert cpp.the_last_name("foo::operator()(int)") == "operator()"


def test_a_line_names_what_it_writes():
    assert cpp.a_line_names("s = Slice(key);", "Slice")
    assert not cpp.a_line_names("ASSERT_EQ(a, Get(b));", "Compare")
    assert cpp.a_line_names("ASSERT_EQ(a, Get(b));", "Get")
    assert not cpp.a_line_names("}", "~Status")
    assert not cpp.a_line_names("if (result) {", "operator bool")
    assert cpp.a_line_names("out << value;", "operator<<")
    assert cpp.a_line_names("f(x);", "operator()")
    assert cpp.a_line_names("v[i] = 1;", "operator[]")



def test_an_alias_names_the_function_it_stands_for():
    ir = (
        '@_ZN1A1BC1Ev = dso_local unnamed_addr alias void (ptr), ptr @_ZN1A1BC2Ev\n'
        'define dso_local void @_ZN1A1BC2Ev(ptr noalias %this) {\n'
    )
    assert cpp.aliases_in(ir) == {"_ZN1A1BC1Ev": "_ZN1A1BC2Ev"}


# One unit: `A`'s vtable holds `A::name`, `use()` calls a register and then
# `A::plain` directly, and `B`'s constructor is declared.
A_UNIT = (
    "@_ZTV1A = linkonce_odr unnamed_addr constant { [3 x ptr] } "
    "{ [3 x ptr] [ptr null, ptr @_ZTI1A, ptr @_ZN1A4nameEv] }\n"
    "@_ZN1AC1Ev = unnamed_addr alias void (ptr), ptr @_ZN1A5plainEv\n"
    "define dso_local void @_Z3usev() !dbg !5 {\n"
    "  call void %vfn(ptr %a), !dbg !9\n"
    "  call void @_ZN1A5plainEv(ptr %a), !dbg !10\n"
    "}\n"
    "declare void @_ZN1BC1Ev(ptr)\n"
)
ELSEWHERE = {"_ZN1A4nameEv": ("a.h", 3), "_ZN1A5plainEv": ("a.h", 7)}


def test_only_a_function_whose_address_is_taken_is_reachable_through_a_register():
    """`A::name` sits in a vtable; `A::plain` is only called, and an alias
    naming it is no pointer anyone calls through."""
    sites = {("u.cc", 4): {("undetermined",), ("in_tree", "a.h", 7)}, ("u.cc", 9): {("outside",)}}
    found = cpp.what_the_ir_cannot_name([A_UNIT], ELSEWHERE, sites)
    assert found["reachable"] == {"a.h": {3}}, found["reachable"]
    assert found["indirect"] == {("u.cc", 4)}
    assert {"use", "B::B"} <= found["functions"], found["functions"]


def test_owner_and_name_reads_what_both_sides_spell_alike():
    assert cpp.owner_and_name("leveldb::Slice::operator=(leveldb::Slice const&)") == "Slice::operator="
    assert cpp.owner_and_name("tinyxml2::MemPoolT<4>::Block::Block()") == "Block::Block"
    assert cpp.owner_and_name("leveldb::Status::ToString[abi:cxx11]() const") == "Status::ToString"


def an_entity(name, kind, line, snippet=""):
    """One declaration of a muundo report, in `f.h`."""
    return {"qualified_name": f"f.h::ns::{name}", "type": kind, "file_path": "f.h",
            "line_number": line, "end_line": line + 2, "source_snippet": snippet}


REPORT = {"entities": [
    an_entity("Plain", "struct", 10),
    an_entity("Built", "struct", 20),
    an_entity("Slice::operator=", "method", 30, "Slice& operator=(const Slice&) = default;"),
    an_entity("Slice::size", "method", 40, "size_t size() const { return n; }"),
    an_entity("Name::name", "method", 50, "virtual const char* name() { return 0; }"),
]}


def test_a_construction_that_compiles_to_no_call_is_set_apart():
    """leveldb's `new ThreadArg[n]`: no unit has a constructor for the struct,
    so no call can confirm it; `Built` has one, and is judged."""
    assert cpp.built_without_a_call(REPORT, {"Built::Built", "Slice::size"}) == {
        ("f.h", 10, 12), ("f.h", 30, 32)}


def test_blind_is_what_the_ir_cannot_name_and_nothing_else():
    """A register call blinds the oracle to a function a pointer can hold,
    at that site only; a trivial construction anywhere; the rest is judged."""
    compiled = {"functions": {"Built::Built"}, "indirect": {("u.cc", 4)},
                "reachable": {"f.h": {51}}}
    blind = cpp.blind_to(REPORT, compiled)
    virtual, plain_method = ("in_tree", "f.h", 50, 52), ("in_tree", "f.h", 40, 42)
    assert blind(("u.cc", 4), {virtual})
    assert not blind(("u.cc", 5), {virtual}), "no register call at that site"
    assert not blind(("u.cc", 4), {plain_method}), "no pointer holds it"
    assert blind(("u.cc", 5), {("in_tree", "f.h", 10, 12)})
    assert not blind(("u.cc", 5), {("in_tree", "f.h", 20, 22)})


def test_a_blind_answer_is_counted_apart_from_precision():
    """Through the shared comparison: the virtual answer at the register
    call is `oracle_blind`, the stranger beside it unconfirmed."""
    compiled = {"functions": set(), "indirect": {("u.cc", 4)}, "reachable": {"f.h": {51}}}
    site = ("u.cc", 4)
    oracle = {site: {("undetermined",), ("in_tree", "f.h", 60)}}
    said = {site: {("in_tree", "f.h", 60, 62), ("in_tree", "f.h", 50, 52),
                   ("in_tree", "f.h", 40, 42)}}
    found = protocol.summarize(cpp.ir_reader.compare(
        oracle, said, {"u.cc": ["x\n"] * 9}, {}, blind=cpp.blind_to(REPORT, compiled)))
    assert (found["answers_confirmed"], found["oracle_blind"],
            found["answers_unconfirmed"]) == (1, 1, 1), found


def a_tree_configured_with(deps):
    """A tree whose build directory holds `deps` under `_deps`, and its root."""
    base = tempfile.mkdtemp()
    root = os.path.join(base, "tree")
    os.makedirs(root)
    open(os.path.join(root, "CMakeLists.txt"), "w", encoding="utf-8").close()
    build = cpp.the_build_directory(root)
    for dep in deps:
        os.makedirs(os.path.join(build, "_deps", dep))
    os.makedirs(build, exist_ok=True)
    with open(os.path.join(build, "compile_commands.json"), "w", encoding="utf-8") as fh:
        json.dump([], fh)
    return root


def test_a_dependency_never_fetched_stops_the_measure():
    root = a_tree_configured_with(["catch2-subbuild", "catch2-build"])
    try:
        cpp.units_the_build_compiles(root)
    except RuntimeError as refused:
        assert "catch2" in str(refused) and "network" in str(refused)
    else:
        raise AssertionError("a partial build was measured")


def test_an_empty_source_directory_is_not_a_fetched_dependency():
    root = a_tree_configured_with(["catch2-subbuild", "catch2-src"])
    assert cpp.dependencies_never_fetched(cpp.the_build_directory(root)) == ["catch2"]


def test_a_fetched_dependency_and_no_dependency_both_pass():
    root = a_tree_configured_with(["catch2-subbuild", "catch2-src/include"])
    assert cpp.units_the_build_compiles(root) == []
    assert cpp.units_the_build_compiles(a_tree_configured_with([])) == []


if __name__ == "__main__":
    for name, test in sorted(globals().items()):
        if name.startswith("test_"):
            test()
    print("ok")
