'use strict';
const fs = require('fs');
const path = require('path');

const results = [];

function record(name, ok, detail) {
    results.push({ name, ok, detail });
    console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? `: ${detail}` : ''}`);
}

function same(actual, expected) {
    return JSON.stringify(actual) === JSON.stringify(expected);
}

function freshDir(...parts) {
    const dir = path.join(process.env.RUNNER_TEMP || require('os').tmpdir(), ...parts);
    fs.rmSync(dir, { recursive: true, force: true });
    fs.mkdirSync(dir, { recursive: true });
    return dir;
}

function readJson(file) {
    return JSON.parse(fs.readFileSync(file, 'utf8'));
}

function finish(label, gating) {
    const failed = results.filter((r) => !r.ok);
    console.log(`\n${label}: ${results.length - failed.length}/${results.length} passed`);
    if (process.env.GITHUB_STEP_SUMMARY) {
        const lines = [`### ${label}`, '', '| Check | Result |', '| --- | --- |'];
        for (const r of results) {
            lines.push(`| ${r.name.replace(/\|/g, '\\|')} | ${r.ok ? 'pass' : `FAIL: ${String(r.detail).replace(/\|/g, '\\|').slice(0, 300)}`} |`);
        }
        fs.appendFileSync(process.env.GITHUB_STEP_SUMMARY, `${lines.join('\n')}\n\n`);
    }
    if (gating && failed.length) {
        process.exitCode = 1;
    }
}

module.exports = { record, same, freshDir, readJson, finish, results };
