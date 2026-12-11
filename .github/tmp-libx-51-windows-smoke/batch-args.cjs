'use strict';
// Usage: node batch-args.cjs <cross-spawn module dir> <label> <gating:true|false>
// Runs .cmd and .bat proxies (the npm cmd-shim / gradlew pattern: %~dp0 plus %*) through cross-spawn and checks
// that every argument reaches the proxied node process verbatim and no cmd.exe metachar is interpreted.
const fs = require('fs');
const path = require('path');
const { record, same, freshDir, readJson, finish } = require('./common.cjs');

const [crossSpawnDir, label, gatingArg] = process.argv.slice(2);
const gating = gatingArg === 'true';
const csDir = path.resolve(crossSpawnDir);
const spawn = require(csDir);
const version = require(path.join(csDir, 'package.json')).version;
console.log(`cross-spawn ${version} from ${csDir}`);

const dir = freshDir(`cs smoke ${label}`, 'dir with spaces');
const out = path.join(dir, 'argv out.json');
fs.copyFileSync(path.join(__dirname, 'echo-args.js'), path.join(dir, 'echo-args.js'));
const proxy = '@echo off\r\nnode "%~dp0echo-args.js" %*\r\n';
fs.writeFileSync(path.join(dir, 'echo-args.cmd'), proxy);
fs.writeFileSync(path.join(dir, 'echo-args.bat'), proxy);
fs.writeFileSync(path.join(dir, 'exit-seven.cmd'), '@exit /b 7\r\n');

const ARGS = [
    'plain',
    'with space',
    '  leading and trailing  ',
    '',
    'C:\\Program Files\\dir with spaces\\file name.txt',
    'trailing backslash\\',
    'quote"inside',
    '"fully quoted"',
    'back\\"slash quote',
    '-PsmokeValue=value with spaces',
    'a&echo injected>injected-1.txt',
    '"&echo injected>injected-2.txt&rem "',
    'x\\"&echo injected>injected-3.txt&rem \\"',
    '| echo injected>injected-4.txt',
    '%OS%',
    '%PATH:~0,3%',
    '!OS!',
    '^caret^',
    '(paren) <lt> >gt',
    ';comma,equals=',
    '*?',
    '`backtick`',
    'unicode \u00fcn\u00efc\u00f6d\u00e9 \u65e5\u672c',
];

const parent = path.dirname(dir);

function markers() {
    return [dir, parent, process.cwd()].flatMap((d) => fs.readdirSync(d).filter((f) => f.startsWith('injected')).map((f) => path.join(d, f)));
}

function check(name, run, keepOutput = false) {
    if (!keepOutput) fs.rmSync(out, { force: true });
    let detail;
    try {
        const status = run();
        const actual = fs.existsSync(out) ? readJson(out) : null;
        const found = markers();
        const mismatches = actual
            ? ARGS.map((a, i) => (a === actual[i] ? null : `#${i} ${JSON.stringify(a)} -> ${JSON.stringify(actual[i])}`)).filter(Boolean)
            : ['no output'];
        if (actual && actual.length !== ARGS.length) mismatches.push(`argc ${actual.length} != ${ARGS.length}`);
        const ok = status === 0 && mismatches.length === 0 && found.length === 0;
        detail = ok ? `${ARGS.length} args verbatim` : `status=${status} mismatches=[${mismatches.join('; ')}] injected=[${found.join(',')}]`;
        record(`${label} ${name}`, ok, detail);
    } catch (e) {
        record(`${label} ${name}`, false, `threw ${e && e.message}`);
    }
    for (const f of markers()) fs.rmSync(f);
}

const env = { ...process.env, SMOKE_OUT: out };

check('sync bare name echo-args (PATHEXT lookup in cwd)', () => spawn.sync('echo-args', ARGS, { cwd: dir, env }).status);
check('sync relative echo-args.bat in cwd (RN CLI gradlew.bat pattern)', () => spawn.sync('echo-args.bat', ARGS, { cwd: dir, env }).status);
check('sync absolute echo-args.cmd path with spaces (Expo gradlew pattern)', () => spawn.sync(path.join(dir, 'echo-args.cmd'), ARGS, { env }).status);
const pathKey = Object.keys(process.env).find((k) => k.toUpperCase() === 'PATH');
check('sync bare name echo-args via PATH', () => spawn.sync('echo-args', ARGS, { cwd: parent, env: { ...env, [pathKey]: `${dir}${path.delimiter}${process.env[pathKey]}` } }).status);

async function asyncCheck() {
    fs.rmSync(out, { force: true });
    const status = await new Promise((resolve, reject) => {
        const child = spawn(path.join(dir, 'echo-args.cmd'), ARGS, { env, stdio: 'inherit' });
        child.on('error', reject);
        child.on('close', resolve);
    });
    check('async absolute echo-args.cmd', () => status, true);
}

(async () => {
    await asyncCheck();
    const exit = spawn.sync('exit-seven', [], { cwd: dir });
    record(`${label} batch exit code propagates`, exit.status === 7, `status=${exit.status}`);
    let threw = null;
    try {
        const r = spawn.sync('echo-args', ['line\nbreak'], { cwd: dir, env });
        threw = r.error ? r.error.message : null;
    } catch (e) {
        threw = e.message;
    }
    record(`${label} line break argument rejected for batch`, threw !== null && markers().length === 0, `error=${threw}`);
    finish(`batch args (${label}, cross-spawn ${version})`, gating);
})();
