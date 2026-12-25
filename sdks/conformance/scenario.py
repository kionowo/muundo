"""The conformance scenario, through the Python SDK."""
import os
import sys

sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "python"))
from muundo_client import MuundoClient, MuundoError  # noqa: E402

URL, DECLARATION = os.environ["MUUNDO_URL"], os.environ["MUUNDO_DECLARATION"]
client = MuundoClient(URL, api_key="secret")


def expect(condition, what):
    if not condition:
        sys.exit(f"python: {what}")


def refused(call, status, reason):
    try:
        call()
    except MuundoError as error:
        expect((error.status, error.reason) == (status, reason), f"refusal {error.status} {error.reason}")
        return
    expect(False, f"no refusal where {reason} was expected")


expect(client.health()["status"] == "ok", "health")
expect(client.info()["name"] == "muundo-server", "info")
report = client.analyze("tree")
expect(len(report["entities"]) == 2, "analyze")
expect(client.verify("tree", report)["verified"] is True, "verify")
saved = client.snapshot("tree", ref="head")
expect(saved["complete"] and saved["ref"] == "head", "snapshot")
found = client.query("search", words="load", excerpts=True)["result"][0]
expect(found["qualified_name"] == "db/store.py::load" and found["excerpt"]["text"].startswith("def load"), "search")
callers = client.query("callers", name="load")
expect(callers["result"][0]["entity"] == "web/page.py::show", "query")
impact = client.query("impact", name="db/store.py")
expect(impact["result"]["files_to_recheck"] == ["db/store.py", "web/page.py"], "impact")
verdict = client.architecture(DECLARATION, "toml", draw="mermaid")
expect(verdict["verdict"] == "violated" and "muundo_observed" in verdict["diagram"], "architecture")
refused(lambda: client.architecture("version = 2", "toml"), 400, "invalid_declaration")
refused(lambda: MuundoClient(URL, api_key="wrong").analyze("tree"), 401, "invalid_api_key")
print("python: ok")
