"""Edits a copy of the project's project.json the way OpenPLC Editor 4.4.0
saves it by itself, for scripts/plc-check.sh.

    python3 plc/edit_project.py watched FILE   add the debugger's watch list
    python3 plc/edit_project.py stray FILE     also add a key the editor never writes

watched does what the editor did to this file when a variable was watched
in its debugger (commit eabe1a2 took in its result): it adds debugVariables,
with a global list and the trip program's list, and writes the instance's
keys in the editor's order (name, task, program). The file is written back
as the editor writes it: 2-space JSON with no newline at the end.
"""

import json
import sys


def main(argv):
    if len(argv) != 3 or argv[1] not in ("watched", "stray"):
        print(__doc__.strip(), file=sys.stderr)
        return 2
    path = argv[2]
    with open(path, encoding="utf-8") as f:
        project = json.load(f)
    data = project["data"]
    resource = data["configuration"]["resource"]
    resource["instances"] = [
        {"name": i["name"], "task": i["task"], "program": i["program"]} for i in resource["instances"]
    ]
    data["debugVariables"] = {"global": [], "pous": {"trip": ["reset_button", "state"]}}
    if argv[1] == "stray":
        data["watchList"] = ["reset_button"]
    with open(path, "w", encoding="utf-8") as f:
        f.write(json.dumps(project, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
