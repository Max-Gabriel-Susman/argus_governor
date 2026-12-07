"""Edits a copy of the project for scripts/plc-check.sh: project.json the
way OpenPLC Editor 4.4.0 saves it by itself, and the Modbus server in two
ways the Opta's build can't honor.

    python3 plc/edit_project.py watched FILE   add the debugger's watch list
    python3 plc/edit_project.py stray FILE     also add a key the editor never writes
    python3 plc/edit_project.py parity DIR     ask RTU for even parity
    python3 plc/edit_project.py nopin DIR      turn the RS-485 pin off

watched does what the editor did to this file when a variable was watched
in its debugger (commit eabe1a2 took in its result): it adds debugVariables,
with a global list and the trip program's list, and writes the instance's
keys in the editor's order (name, task, program). The file is written back
as the editor writes it: 2-space JSON with no newline at the end.
"""

import json
import os
import sys


def edit_json(path, change):
    with open(path, encoding="utf-8") as f:
        text = f.read()
    value = json.loads(text)
    change(value)
    with open(path, "w", encoding="utf-8") as f:
        f.write(json.dumps(value, indent=2) + ("\n" if text.endswith("\n") else ""))


def no_pin(device):
    for screens in (device["vendorScreenData"], device["vendorScreenDataByBoard"]["Arduino Opta"]):
        screens["serial"]["enable_rs485_en_pin"] = False


def main(argv):
    if len(argv) != 3 or argv[1] not in ("watched", "stray", "parity", "nopin"):
        print(__doc__.strip(), file=sys.stderr)
        return 2
    if argv[1] == "parity":
        edit_json(os.path.join(argv[2], "devices", "servers", "modbus.json"),
                  lambda server: server["modbusSlaveConfig"].update(parity="E"))
        return 0
    if argv[1] == "nopin":
        edit_json(os.path.join(argv[2], "devices", "configuration.json"), no_pin)
        return 0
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
