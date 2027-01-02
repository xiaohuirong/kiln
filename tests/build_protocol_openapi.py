"""Cross-check the Rust golden wire fixtures against the OpenAPI 3.1 schemas."""

from copy import deepcopy
import json
from pathlib import Path

from jsonschema import Draft202012Validator
import yaml


ROOT = Path(__file__).resolve().parents[1]
document = yaml.safe_load((ROOT / "docs/image-build-openapi.yaml").read_text())
fixtures = ROOT / "crates/kiln-build-protocol/tests/fixtures"
schemas = document["components"]["schemas"]
for schema in schemas.values():
    Draft202012Validator.check_schema(schema)


def validator(name):
    return Draft202012Validator({
        "components": {"schemas": schemas},
        "$ref": f"#/components/schemas/{name}",
    })


fixture_schemas = {
    "request": "BuildRequest",
    "worker": "WorkerCapabilities",
    "claim": "Claim",
    "heartbeat": "Heartbeat",
    "append": "LogAppend",
    "ack": "LogAck",
    "page": "LogPage",
    "artifact": "Artifact",
    "completion": "Completion",
    "job": "Job",
    "error": "BuildError",
    "failure": "Completion",
}

image = json.loads((fixtures / "arch-image.json").read_text())
package = json.loads((fixtures / "arch-package.json").read_text())
for fixture in (image, package):
    assert fixture.keys() == fixture_schemas.keys()
    for field, schema in fixture_schemas.items():
        validator(schema).validate(fixture[field])

request = validator("BuildRequest")
for source, path, bad_value in (
    (image, ("version",), 2),
    (image, ("target", "namcap"), "warn"),
    (image, ("target", "arch"), "armv7"),
    (image, ("target", "target_format"), "vhdx"),
    (image, ("target", "disk_gib"), 128),
    (image, ("target", "packages"), ["tree", "tree"]),
    (image, ("target", "packages"), [f"p{i}" for i in range(65)]),
    (image, ("target", "packages"), ["../foo"]),
    (image, ("target", "packages"), ["tree\n"]),
    (image, ("recipe", "sha256"), "A" * 64),
    (package, ("target", "packages"), ["tree"]),
    (package, ("target", "target_format"), "iso"),
    (package, ("recipe", "schema"), 0),
):
    invalid = deepcopy(source["request"])
    parent = invalid if len(path) == 1 else invalid[path[0]]
    parent[path[-1]] = bad_value
    assert not request.is_valid(invalid), (path, bad_value)

assert not validator("Completion").is_valid({"outcome": "cancelled", "manifest": {}})
assert not validator("Completion").is_valid({"outcome": "failed", "error": image["error"]})
assert not validator("Job").is_valid({"id": 1, "state": {"status": "queued", "generation": 1}})

paths = document["paths"]
download = paths["/jobs/{job_id}/artifacts/{name}"]["get"]
assert document["security"] == [{"ClientBearer": []}]
assert {"200", "206", "401", "403", "416"} <= download["responses"].keys()
assert {"Range", "If-Range"} <= {entry["name"] for entry in download["parameters"]}
assert "Content-Range" not in download["responses"]["200"]["headers"]
assert "Content-Range" in download["responses"]["206"]["headers"]
for name, operations in paths.items():
    if name.startswith("/worker/"):
        for method, operation in operations.items():
            if method in ("post", "put"):
                assert operation["security"] == [{"WorkerBearer": []}], name
print("Image Build OpenAPI and both positive and negative wire contracts passed")
