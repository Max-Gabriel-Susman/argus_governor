// Compiles plc/governor_plc to C++ the way OpenPLC Editor 4.4.0 does, with
// STruC++ 0.8.1, and checks the project files the build reads.
//
//   node plc/compile.mjs --modules DIR [--project DIR] --out DIR
//
// DIR for --modules holds the node_modules that scripts/plc-check.sh
// installs from plc/package-lock.json (strucpp and zod). The output
// directory gets what the editor's build writes for the program:
// program.st, the per-POU split STruC++ was given, and STruC++'s C++
// (configuration.cpp, pou_TRIP.cpp, generated.hpp, generated_debug.cpp),
// and comms-defines.h, the `//Comms Configuration` block the editor's
// board build should write into its defines.h for this project.
//
// The editor's steps, mirrored for what this project uses and refused for
// anything else, so a project this can't compile the editor's way fails
// here rather than compiling some other way:
//   1. Read pous/programs/*.st as parseTextualPouFromString reads them
//      (frontend/utils/PLC/pou-text-parser.ts): the documentation comment,
//      the PROGRAM header, the declarations from the first VAR to the last
//      END_VAR, and the body after them, trimmed.
//   2. Write program.st as the ST transpiler does
//      (backend/shared/transpilers/st-transpiler): each POU with its
//      unlocated VAR block before its located one, declarations as
//      `name AT %loc : TYPE := init;`, the body re-indented by 2, then the
//      CONFIGURATION from project.json's tasks and instances.
//   3. Split program.st into one file per POU and _config.st as
//      splitProgramSt does (backend/shared/utils/PLC/split-program-st.ts).
//   4. Call strucpp.compile with the options program-build-pipeline.ts
//      passes: headerFileName generated.hpp, debug, lineMapping, every
//      bundled .stlib (sorted by file name), no provided headers, no POU
//      includes, and the MD5 of program.st.
// Before that, it checks the project files against the shapes the editor's
// schemas accept, narrowed to what this project uses (with one thing the
// build ignores: the debugger's watch list, debugVariables, which the editor
// writes into project.json whenever a variable is watched), and that every
// located variable is backed, as the editor's I/O image check does: a bit
// by a channel in the board's I/O mapping, a %MW word by the Modbus
// server's %MW count. When this was written, its output was compared byte
// for byte with the editor's own pipeline run on this project; nothing
// here runs the editor's code.

import { createHash } from 'node:crypto'
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from 'node:fs'
import { createRequire } from 'node:module'
import path from 'node:path'
import { fileURLToPath } from 'node:url'

const USAGE = `usage: node plc/compile.mjs --modules DIR [--project DIR] --out DIR

Compiles the OpenPLC project (default plc/governor_plc) with STruC++ the
way OpenPLC Editor 4.4.0 does, after checking the project files the build
reads. DIR for --modules holds node_modules with strucpp and zod, as
scripts/plc-check.sh installs them.`

function fail(message) {
  console.error(`compile: ${message}`)
  process.exit(1)
}

function parseArgs(argv) {
  const here = path.dirname(fileURLToPath(import.meta.url))
  const args = { project: path.join(here, 'governor_plc'), modules: null, out: null }
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i]
    if (a === '-h' || a === '--help') {
      console.log(USAGE)
      process.exit(0)
    }
    if (a === '--project' || a === '--modules' || a === '--out') {
      if (i + 1 >= argv.length) fail(`${a} needs a directory`)
      args[a.slice(2)] = argv[++i]
    } else {
      fail(`unknown argument ${a}\n${USAGE}`)
    }
  }
  if (!args.modules || !args.out) fail(`--modules and --out are required\n${USAGE}`)
  return args
}

// ---------------------------------------------------------------- reading

function readJson(project, rel) {
  const file = path.join(project, rel)
  if (!existsSync(file)) fail(`${rel} is missing`)
  const text = readFileSync(file, 'utf8')
  if (text.endsWith('\n')) fail(`${rel} ends with a newline; the editor writes none`)
  let value
  try {
    value = JSON.parse(text)
  } catch (e) {
    fail(`${rel} is not JSON: ${e.message}`)
  }
  if (JSON.stringify(value, null, 2) !== text) fail(`${rel} is not laid out as the editor writes it (2-space JSON)`)
  return value
}

// The parts of the editor's schemas (backend/shared/types/PLC/open-plc.ts
// and devices/) that this build depends on, strict where the build reads a
// field, so a misspelled key fails here instead of being dropped on load.
function schemas(z) {
  const task = z
    .object({
      name: z.string().min(1),
      triggering: z.literal('Cyclic'),
      interval: z.string().regex(/^T#\d+ms$/),
      priority: z.number().int().min(0),
    })
    .strict()
  const instance = z.object({ name: z.string().min(1), program: z.string().min(1), task: z.string().min(1) }).strict()
  const project = z
    .object({
      meta: z.object({ name: z.string().min(1), type: z.literal('plc-project') }).strict(),
      data: z
        .object({
          dataTypes: z.array(z.never()),
          globalVariableLists: z.array(z.never()),
          pous: z.array(z.never()),
          configuration: z
            .object({
              resource: z
                .object({ tasks: z.array(task).length(1), instances: z.array(instance).length(1), globalVariables: z.array(z.never()) })
                .strict(),
            })
            .strict(),
          libraries: z.array(z.never()),
          // The debugger's watch list, which the editor saves into
          // project.json by itself whenever a variable is watched: names
          // of global variables, and of each POU's variables. The build
          // never reads it, so it's accepted in the shape the editor
          // writes and ignored.
          debugVariables: z
            .object({ global: z.array(z.string()).optional(), pous: z.record(z.string(), z.array(z.string())).optional() })
            .strict()
            .optional(),
        })
        .strict(),
    })
    .strict()
  const count = z.number().int().min(0)
  const server = z
    .object({
      name: z.string().min(1),
      protocol: z.literal('modbus-tcp'),
      modbusSlaveConfig: z
        .object({
          enabled: z.literal(true),
          // TCP alone, or TCP and RTU: one server with two transports, as
          // the editor keeps them.
          transports: z.union([z.tuple([z.literal('tcp')]), z.tuple([z.literal('tcp'), z.literal('rtu')])]),
          networkInterface: z.string(),
          port: z.number().int().min(1).max(65535),
          slaveId: z.number().int().min(1).max(247),
          // RTU's line. The editor's schema takes a parity, but its
          // baremetal build never passes one on (see comms below).
          serialPort: z.string().min(1).optional(),
          baudRate: z.number().int().positive().optional(),
          parity: z.enum(['N', 'E', 'O']).optional(),
          bufferMapping: z
            .object({
              holdingRegisters: z.object({ qwCount: count, mwCount: count, mdCount: count, mlCount: count }).strict(),
              coils: z.object({ qxBits: count, mxBits: count }).strict(),
              discreteInputs: z.object({ ixBits: count }).strict(),
              inputRegisters: z.object({ iwCount: count }).strict(),
            })
            .strict(),
        })
        .strict(),
    })
    .strict()
  const ipv4 = z.string().regex(/^(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)(\.(25[0-5]|2[0-4]\d|1\d\d|[1-9]?\d)){3}$/)
  const network = z
    .object({
      enabled: z.literal(true),
      interface: z.string().min(1),
      enable_dhcp: z.literal(false),
      ip_address: ipv4,
      subnet: ipv4,
      gateway: z.union([z.literal(''), ipv4]),
      dns: z.union([z.literal(''), ipv4]),
    })
    .strict()
  const ioEntry = z
    .object({ channelName: z.string().min(1), iecAddress: z.string().regex(/^%[IQ]X\d+\.[0-7]$/) })
    .passthrough()
  // The serial screen: the RS-485 driver-enable pin the build drives
  // while it sends. The default UART's baud_rate isn't set here, so it
  // stays the package's.
  const serial = z.object({ enable_rs485_en_pin: z.boolean(), rs485_en_pin: z.string().regex(/^\d+$/) }).strict()
  const screens = z
    .object({ 'io-mapping': z.object({ entries: z.array(ioEntry) }).passthrough(), serial: serial.optional(), network })
    .passthrough()
  const device = z
    .object({
      deviceBoard: z.literal('Arduino Opta'),
      vendorScreenData: screens,
      vendorScreenDataByBoard: z.object({ 'Arduino Opta': screens }).passthrough(),
    })
    .passthrough()
  return { project, server, device }
}

function check(schema, value, rel) {
  const result = schema.safeParse(value)
  if (!result.success) {
    const issues = result.error.issues.map((i) => `${i.path.join('.') || '(top)'}: ${i.message}`)
    fail(`${rel} doesn't fit what the build reads:\n  ${issues.join('\n  ')}`)
  }
}

// --------------------------------------------------------------- the POU

const COMMENT = /\(\*[\s\S]*?\*\)/g

function parsePou(text, rel) {
  if (text.endsWith('\n')) fail(`${rel} ends with a newline; the editor writes none`)
  let rest = text
  const doc = /^\s*\(\*[\s\S]*?\*\)/.exec(rest)
  if (doc) rest = rest.slice(doc[0].length)
  const header = /^\s*PROGRAM\s+(\w+)/i.exec(rest)
  if (!header) fail(`${rel}: no PROGRAM header (only programs are compiled here)`)
  const name = header[1]
  const afterHeader = rest.slice(header[0].length)
  const firstVar = afterHeader.search(/\bVAR\b/i)
  const endMatches = [...afterHeader.matchAll(/\bEND_VAR\b/gi)]
  if (firstVar === -1 || endMatches.length === 0) fail(`${rel}: no VAR ... END_VAR block`)
  const last = endMatches[endMatches.length - 1]
  const declarations = afterHeader.slice(firstVar, last.index + last[0].length)
  const tail = afterHeader.slice(last.index + last[0].length)
  const end = tail.search(/\bEND_PROGRAM\b/i)
  if (end === -1) fail(`${rel}: no END_PROGRAM`)
  if (tail.slice(end).replace(/^END_PROGRAM/i, '') !== '') fail(`${rel}: text after END_PROGRAM`)
  return { name, variables: parseDeclarations(declarations, rel), body: tail.slice(0, end).trim() }
}

function parseDeclarations(text, rel) {
  const blocks = [...text.replace(COMMENT, ' ').matchAll(/\b(VAR\w*)\b([^]*?)\bEND_VAR\b/gi)]
  const variables = []
  for (const [, keyword, inner] of blocks) {
    if (keyword.toUpperCase() !== 'VAR') fail(`${rel}: ${keyword} blocks aren't compiled here, only VAR`)
    if (/^\s*(CONSTANT|RETAIN)\b/i.test(inner)) fail(`${rel}: qualified VAR blocks aren't compiled here`)
    for (const decl of inner.split(';')) {
      if (decl.trim() === '') continue
      const m = /^\s*(\w+)\s*:\s*(\w+)\s*(?:AT\s+(%[IQM][XWDLB]\d+(?:\.\d+)?))?\s*(?::=\s*(.+?))?\s*$/is.exec(decl)
      if (!m) fail(`${rel}: can't read the declaration "${decl.trim()}"`)
      const [, vname, type, location, init] = m
      if (/^W?STRING$/i.test(type)) fail(`${rel}: ${vname}: STRING initial values aren't compiled here`)
      variables.push({ name: vname, type, location, initialValue: init?.trim() })
    }
  }
  return variables
}

// ------------------------------------------------------------ program.st

function splitLines(text) {
  if (text.length === 0) return []
  const lines = text.split(/\r\n|\r|\n/)
  if (lines[lines.length - 1] === '') lines.pop()
  return lines
}

function reIndent(text, spaces) {
  const lines = splitLines(text)
  const first = lines.find((l) => l.trim().length > 0)
  if (first === undefined) return ''
  const lead = first.length - first.trimStart().length
  const indent = ' '.repeat(Math.max(0, spaces - lead))
  return lines.map((l) => (l === '' ? '\n' : `${indent}${l}\n`)).join('')
}

function emitPou(pou) {
  let out = `PROGRAM ${pou.name}\n`
  const groups = [pou.variables.filter((v) => !v.location), pou.variables.filter((v) => v.location)]
  for (const vars of groups) {
    if (vars.length === 0) continue
    out += '  VAR\n'
    for (const v of vars) {
      out += `    ${v.name} ${v.location ? `AT ${v.location} ` : ''}: ${v.type}`
      if (v.initialValue !== undefined && v.initialValue !== '') out += ` := ${v.initialValue}`
      out += ';\n'
    }
    out += '  END_VAR\n'
  }
  out += '\n'
  if (pou.body.length > 0) out += reIndent(pou.body, 2)
  return out + 'END_PROGRAM\n\n'
}

function emitConfiguration(resource) {
  const tasks = [...resource.tasks].sort((a, b) => a.priority - b.priority)
  let out = '\nCONFIGURATION Config0\n'
  out += '\n  RESOURCE Res0 ON PLC\n'
  for (const t of tasks) out += `    TASK ${t.name}(INTERVAL := ${t.interval},PRIORITY := ${t.priority});\n`
  for (const t of tasks) {
    for (const i of resource.instances) if (i.task === t.name) out += `    PROGRAM ${i.name} WITH ${t.name} : ${i.program};\n`
  }
  return out + '  END_RESOURCE\nEND_CONFIGURATION\n'
}

function splitProgramSt(source, pous) {
  const lines = source.split('\n')
  const files = []
  for (const pou of pous) {
    const start = lines.findIndex((l) => new RegExp(`^PROGRAM\\s+${pou.name}\\b`, 'i').test(l))
    const end = lines.findIndex((l, i) => i > start && /^END_PROGRAM\b/i.test(l))
    if (start === -1 || end === -1) fail(`program.st: can't find ${pou.name} to split it out`)
    files.push([`${pou.name}.st`, lines.slice(start, end + 1).join('\n') + '\n'])
  }
  const cs = lines.findIndex((l) => /^CONFIGURATION\b/i.test(l))
  const ce = lines.findIndex((l, i) => i > cs && /^END_CONFIGURATION\b/i.test(l))
  if (cs === -1 || ce === -1) fail("program.st: can't find the CONFIGURATION to split it out")
  files.push(['_config.st', lines.slice(cs, ce + 1).join('\n') + '\n'])
  return files
}

// ------------------------------------------------------------- the comms

// The Arduino Opta's RS-485, from ArduinoCore-mbed's OPTA variant
// (pins_arduino.h and variant.cpp): RS485_SERIAL_PORT is Serial2, the
// transceiver's driver enable (RS485_DEFAULT_DE_PIN, PB_14) is Arduino pin
// 56, and its receiver enable (RS485_DEFAULT_RE_PIN, PB_13, low to
// receive) is pin 55.
const OPTA_RS485_PORT = 'Serial2'
const OPTA_RS485_DE_PIN = '56'
// The UART the editor's own connection uses on the Opta, which is USB.
const OPTA_DEFAULT_SERIAL = 'Serial'

// The `//Comms Configuration` block the editor's baremetal build writes
// into defines.h for this project, by the rules OpenPLC Editor 4.4.0
// follows (backend/shared/compile/steps/modbus-defines.ts there): RTU on
// a UART of its own gets that UART, the server's baud and slave id,
// MBSERIAL_ON_SECONDARY and the RS-485 pin; the network gets the static
// address as byte lists, 0 for what's unset; TCP gets its port. Written
// here to compare with what the editor builds (scripts/plc-check.sh
// defines), and refused for anything this project doesn't use.
function emitComms(config, screens) {
  const lines = ['//Comms Configuration']
  if (config.transports.includes('rtu')) {
    if (config.serialPort !== OPTA_RS485_PORT) fail(`devices/servers: RTU is on ${config.serialPort ?? 'the default UART'}; the Opta's RS-485 is ${OPTA_RS485_PORT}`)
    if (!config.baudRate) fail('devices/servers: RTU on a UART of its own needs its baudRate')
    if (config.parity !== undefined && config.parity !== 'N') {
      fail(`devices/servers: RTU parity ${config.parity}, but the editor's baremetal build opens the UART at 8N1 whatever the server says`)
    }
    const pin = screens.serial
    if (!pin || pin.enable_rs485_en_pin !== true || pin.rs485_en_pin !== OPTA_RS485_DE_PIN) {
      fail(`devices/configuration.json: RTU on the Opta needs the serial screen's RS-485 pin on, at ${OPTA_RS485_DE_PIN} (its transceiver's driver enable)`)
    }
    lines.push(`#define MBSERIAL_IFACE ${config.serialPort}`)
    lines.push(`#define MBSERIAL_BAUD ${config.baudRate}`)
    lines.push(`#define MBSERIAL_SLAVE ${config.slaveId}`)
    lines.push(config.serialPort === OPTA_DEFAULT_SERIAL ? '#define MBSERIAL_SHARES_DEBUG_SERIAL' : '#define MBSERIAL_ON_SECONDARY')
    lines.push(`#define MBSERIAL_TXPIN ${pin.rs485_en_pin}`)
    lines.push('#define MBSERIAL')
  } else if (screens.serial) {
    fail('devices/configuration.json: an RS-485 pin with no RTU to drive it')
  }
  const net = screens.network
  if (net.interface !== 'Ethernet') fail(`devices/configuration.json: network interface ${net.interface}; the Opta's is Ethernet`)
  const bytes = (ip) => (ip ? ip.split('.').join(', ') : '0')
  lines.push('#define MBTCP_MAC 0')
  lines.push(`#define MBTCP_IP ${bytes(net.ip_address)}`)
  lines.push(`#define MBTCP_DNS ${bytes(net.dns)}`)
  lines.push(`#define MBTCP_GATEWAY ${bytes(net.gateway)}`)
  lines.push(`#define MBTCP_SUBNET ${bytes(net.subnet)}`)
  lines.push('#define MBTCP_ETHERNET')
  lines.push('#define OPLC_NET_ENABLED')
  lines.push(`#define MBTCP_PORT ${config.port}`)
  lines.push('#define MBTCP')
  lines.push('#define MODBUS_ENABLED')
  return lines.join('\n') + '\n'
}

// ------------------------------------------------------------------ main

const args = parseArgs(process.argv.slice(2))
const require = createRequire(path.join(path.resolve(args.modules), 'node_modules', 'x.js'))
let strucpp, z
try {
  strucpp = require('strucpp')
  z = require('zod').z
} catch (e) {
  fail(`can't load strucpp and zod from ${args.modules}: ${e.message}`)
}

const s = schemas(z)
const project = readJson(args.project, 'project.json')
check(s.project, project, 'project.json')
const device = readJson(args.project, 'devices/configuration.json')
check(s.device, device, 'devices/configuration.json')
readJson(args.project, 'devices/pin-mapping.json')
const serverDir = path.join(args.project, 'devices', 'servers')
const servers = existsSync(serverDir) ? readdirSync(serverDir).filter((f) => f.endsWith('.json')).sort() : []
if (servers.length !== 1) fail(`devices/servers should hold one Modbus server, not ${servers.length}`)
const server = readJson(args.project, `devices/servers/${servers[0]}`)
check(s.server, server, `devices/servers/${servers[0]}`)
if (`${server.name}.json` !== servers[0]) fail(`devices/servers/${servers[0]} names the server ${server.name}`)

const resource = project.data.configuration.resource
const pouDir = path.join(args.project, 'pous', 'programs')
const pous = readdirSync(pouDir)
  .filter((f) => f.endsWith('.st'))
  .sort()
  .map((f) => {
    const pou = parsePou(readFileSync(path.join(pouDir, f), 'utf8'), `pous/programs/${f}`)
    if (`${pou.name}.st` !== f) fail(`pous/programs/${f} holds PROGRAM ${pou.name}`)
    return pou
  })
for (const i of resource.instances) {
  if (!pous.some((p) => p.name === i.program)) fail(`project.json: instance ${i.name} runs ${i.program}, which isn't in pous/programs`)
  if (!resource.tasks.some((t) => t.name === i.task)) fail(`project.json: instance ${i.name} names task ${i.task}, which isn't there`)
}

// The board's channels, as the I/O mapping screen lists them. The editor
// builds from vendorScreenData, which always mirrors its copy for the board
// in vendorScreenDataByBoard, so the two have to agree.
const screens = device.vendorScreenData
if (JSON.stringify(screens) !== JSON.stringify(device.vendorScreenDataByBoard['Arduino Opta'])) {
  fail("devices/configuration.json: vendorScreenData differs from vendorScreenDataByBoard's copy for the Arduino Opta")
}
const channels = new Map(screens['io-mapping'].entries.map((e) => [e.iecAddress, e.channelName]))

// Every located variable has to be backed, as the editor's build checks:
// a bit in %IX or %QX by one of the board's channels, and a word in %MW by
// the Modbus server's %MW count. Nothing else is backed in this project.
const mwCount = server.modbusSlaveConfig.bufferMapping.holdingRegisters.mwCount
for (const pou of pous) {
  for (const v of pou.variables) {
    if (!v.location) continue
    const word = /^%MW(\d+)$/.exec(v.location)
    if (word) {
      if (Number(word[1]) >= mwCount) fail(`${pou.name}.${v.name} is at ${v.location}, past the Modbus server's ${mwCount} %MW words`)
      continue
    }
    if (!/^%[IQ]X/.test(v.location)) fail(`${pou.name}.${v.name} is at ${v.location}, which nothing in the project backs`)
    if (!channels.has(v.location)) fail(`${pou.name}.${v.name} is at ${v.location}, which no Opta channel in the I/O mapping is`)
    console.log(`compile: ${pou.name}.${v.name} at ${v.location} is the Opta's ${channels.get(v.location)}`)
  }
}

const comms = emitComms(server.modbusSlaveConfig, screens)
const programSt = pous.map(emitPou).join('') + emitConfiguration(resource)
const split = splitProgramSt(programSt, pous)
const libdir = path.join(path.dirname(require.resolve('strucpp/package.json')), 'libs')
const libraries = readdirSync(libdir)
  .filter((f) => f.endsWith('.stlib'))
  .sort()
  .map((f) => strucpp.loadStlibFromString(readFileSync(path.join(libdir, f), 'utf8')))
const md5 = createHash('md5').update(programSt).digest('hex')
const result = strucpp.compile(split[0][1], {
  headerFileName: 'generated.hpp',
  fileName: split[0][0],
  debug: true,
  lineMapping: true,
  libraries,
  providedHeaders: [],
  md5,
  pouIncludes: [],
  additionalSources: split.slice(1).map(([fileName, source]) => ({ fileName, source })),
})
const where = (d) => `${d.file ?? ''}:${d.line ?? '?'}:${d.column ?? '?'}: ${d.message}`
for (const w of result.warnings ?? []) console.error(`compile: STruC++ warning: ${where(w)}`)
if (!result.success) fail(`STruC++ refused the program:\n  ${result.errors.map(where).join('\n  ')}`)

mkdirSync(path.join(args.out, 'split'), { recursive: true })
writeFileSync(path.join(args.out, 'program.st'), programSt)
writeFileSync(path.join(args.out, 'comms-defines.h'), comms)
for (const [name, source] of split) writeFileSync(path.join(args.out, 'split', name), source)
const outputs = result.cppFiles?.length > 0 ? result.cppFiles : [{ name: 'generated.cpp', content: result.cppCode }]
outputs.push({ name: 'generated.hpp', content: result.headerCode })
if (result.debugTableCpp !== undefined) outputs.push({ name: 'generated_debug.cpp', content: result.debugTableCpp })
for (const f of outputs) writeFileSync(path.join(args.out, f.name), f.content)
console.log(`compile: STruC++ compiled ${pous.map((p) => p.name).join(', ')} into ${outputs.map((f) => f.name).join(', ')}`)
console.log(`compile: serving Modbus over ${server.modbusSlaveConfig.transports.join(' and ')}; the comms block the editor should write is in comms-defines.h`)
