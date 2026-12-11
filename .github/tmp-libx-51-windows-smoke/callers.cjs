'use strict';
// Usage: node callers.cjs <fixture dir> <bare|expo>
// Drives the installed React Native CLI / Expo CLI launch code against the real Gradle wrapper that the installed
// @react-native/gradle-plugin ships, in a project directory containing spaces, and checks what Gradle received.
const fs = require('fs');
const path = require('path');
const { createRequire } = require('module');
const { record, same, freshDir, readJson, finish } = require('./common.cjs');

const fixture = path.resolve(process.argv[2]);
const kind = process.argv[3];
const req = createRequire(path.join(fixture, 'package.json'));

function resolveFrom(fromFile, id) {
    return createRequire(fromFile).resolve(id);
}

const crossSpawn = req.resolve('cross-spawn');
const csVersion = req('cross-spawn/package.json').version;
record(`${kind} hoisted cross-spawn is 7.1.2`, csVersion === '7.1.2', `${csVersion} at ${crossSpawn}`);

const callerChains = kind === 'bare'
    ? [['@react-native-community/cli-platform-android/package.json', 'execa']]
    : [['@expo/cli/package.json', '@expo/spawn-async'], ['@expo/package-manager/package.json', '@expo/spawn-async']];
for (const [pkg, spawner] of callerChains) {
    const spawnerPath = resolveFrom(req.resolve(pkg), spawner);
    const viaCaller = resolveFrom(spawnerPath, 'cross-spawn');
    record(`${kind} ${pkg.split('/package.json')[0]} -> ${spawner} -> cross-spawn`, viaCaller === crossSpawn, viaCaller);
}

const pluginDir = path.dirname(req.resolve('@react-native/gradle-plugin/package.json'));
const root = freshDir(`gradle smoke ${kind}`, 'android project');
const out = path.join(root, 'gradle start parameter.json');
for (const f of ['gradlew', 'gradlew.bat', 'gradle/wrapper/gradle-wrapper.jar', 'gradle/wrapper/gradle-wrapper.properties']) {
    fs.mkdirSync(path.dirname(path.join(root, f)), { recursive: true });
    fs.copyFileSync(path.join(pluginDir, f), path.join(root, f));
}
fs.chmodSync(path.join(root, 'gradlew'), 0o755);
fs.writeFileSync(path.join(root, 'gradle.properties'), 'org.gradle.daemon=false\n');
fs.writeFileSync(path.join(root, 'settings.gradle'), `rootProject.name = 'smoke'
include ':app'
def sp = gradle.startParameter
def target = System.getenv('SMOKE_OUT')
if (target) {
    new File(target).text = groovy.json.JsonOutput.toJson([
        taskNames: sp.taskNames,
        excludedTaskNames: (sp.excludedTaskNames as List).sort(),
        projectProperties: sp.projectProperties,
        configureOnDemand: sp.configureOnDemand,
        settingsDir: settingsDir.absolutePath,
        gradleVersion: gradle.gradleVersion,
    ])
}
`);
fs.writeFileSync(path.join(root, 'build.gradle'), `allprojects {
    ['assembleDebug', 'installDebug', 'lint', 'test'].each { name -> tasks.register(name) }
}
`);
fs.mkdirSync(path.join(root, 'app'));
console.log(`Gradle wrapper from ${pluginDir}: ${fs.readFileSync(path.join(root, 'gradle/wrapper/gradle-wrapper.properties'), 'utf8').match(/distributionUrl=.*/)[0]}`);
process.env.SMOKE_OUT = out;

const spacedPath = path.join(root, 'dir with spaces', 'file name.txt');

function checkGradle(name, expected, run) {
    return Promise.resolve()
        .then(() => {
            fs.rmSync(out, { force: true });
            return run();
        })
        .then(() => {
            const got = readJson(out);
            const problems = [];
            for (const [key, value] of Object.entries(expected)) {
                const actual = key === 'projectProperties' ? Object.fromEntries(Object.keys(value).map((k) => [k, got.projectProperties[k]])) : got[key];
                if (!same(actual, value)) problems.push(`${key}: expected ${JSON.stringify(value)} got ${JSON.stringify(actual)}`);
            }
            if (path.resolve(got.settingsDir).toLowerCase() !== root.toLowerCase()) problems.push(`settingsDir ${got.settingsDir}`);
            record(`${kind} ${name}`, problems.length === 0, problems.length ? problems.join('; ') : `Gradle ${got.gradleVersion} in "${got.settingsDir}" got tasks ${JSON.stringify(got.taskNames)} props ${JSON.stringify(got.projectProperties)}`);
        })
        .catch((e) => record(`${kind} ${name}`, false, `threw ${e && (e.stack || e.message)}`));
}

const props = {
    reactNativeDevServerPort: '8081',
    reactNativeArchitectures: 'arm64-v8a,x86_64',
    smokeSpace: 'value with spaces',
    smokePath: spacedPath,
};
const propArgs = Object.entries(props).map(([k, v]) => `-P${k}=${v}`);

(async () => {
    if (kind === 'bare') {
        const { build } = req('@react-native-community/cli-platform-android/build/commands/buildAndroid/index.js');
        const cwd = process.cwd();
        await checkGradle('RN CLI build-android build() -> execa.sync(gradlew.bat) with spaced args/paths', {
            taskNames: ['app:assembleDebug'],
            projectProperties: props,
        }, () => build(['app:assembleDebug', ...propArgs], root));
        process.chdir(cwd);
    } else {
        const gradle = req('@expo/cli/build/src/start/platforms/android/gradle.js');
        await checkGradle('Expo CLI assembleAsync() -> spawn-async(gradlew.bat)', {
            taskNames: ['app:assembleDebug'],
            excludedTaskNames: ['lint', 'test'],
            configureOnDemand: true,
            projectProperties: { reactNativeDevServerPort: '8081', reactNativeArchitectures: 'arm64-v8a,x86_64' },
        }, () => gradle.assembleAsync(root, { variant: 'debug', appName: 'app', port: 8081, architectures: 'arm64-v8a,x86_64' }));
        await checkGradle('Expo CLI spawnGradleAsync() with spaced args/paths', {
            taskNames: ['app:installDebug'],
            projectProperties: props,
        }, () => gradle.spawnGradleAsync(root, { port: 8081, architectures: 'arm64-v8a,x86_64', args: ['app:installDebug', '-PsmokeSpace=value with spaces', `-PsmokePath=${spacedPath}`] }));

        const pm = req('@expo/package-manager');
        const scriptDir = freshDir(`pm smoke`, 'dir with spaces');
        fs.copyFileSync(path.join(__dirname, 'echo-args.js'), path.join(scriptDir, 'echo-args.js'));
        fs.writeFileSync(path.join(scriptDir, 'package.json'), JSON.stringify({ name: 'pm-smoke', private: true, scripts: { 'echo-args': 'node echo-args.js' } }));
        const pmOut = path.join(scriptDir, 'argv.json');
        // npm run re-joins script arguments through its own shell, so only space-bearing arguments are checked through it
        const allArgs = { PnpmPackageManager: ['arg with spaces', 'C:\\Program Files\\x y\\z.txt', 'quote"inside', 'a&b', '%OS%'], NpmPackageManager: ['arg with spaces', 'C:\\Program Files\\x y\\z.txt'] };
        for (const [Name, ctor] of [['PnpmPackageManager', pm.PnpmPackageManager], ['NpmPackageManager', pm.NpmPackageManager]]) {
            try {
                const pmArgs = allArgs[Name];
                fs.rmSync(pmOut, { force: true });
                const runArgs = Name === 'NpmPackageManager'
                    ? ['run', 'echo-args', '--', ...pmArgs]
                    : ['exec', 'node', path.join(scriptDir, 'echo-args.js'), ...pmArgs];
                const manager = new ctor({ cwd: Name === 'NpmPackageManager' ? scriptDir : fixture, env: { ...process.env, SMOKE_OUT: pmOut } });
                const versionOut = (await manager.versionAsync()).trim();
                await manager.runAsync(runArgs);
                const got = readJson(pmOut);
                record(`expo @expo/package-manager ${Name} (${manager.bin} ${versionOut}) forwards args`, same(got, pmArgs), `got ${JSON.stringify(got)}`);
            } catch (e) {
                record(`expo @expo/package-manager ${Name}`, false, `threw ${e && e.message} stdout=${JSON.stringify(e && e.stdout)} stderr=${JSON.stringify(e && e.stderr)}`);
            }
        }
        // Diagnostic: the same npm run without npm.cmd or cross-spawn, to attribute any npm failure
        const npmCli = path.join(path.dirname(process.execPath), 'node_modules', 'npm', 'bin', 'npm-cli.js');
        if (fs.existsSync(npmCli)) {
            fs.rmSync(pmOut, { force: true });
            const direct = require('child_process').spawnSync(process.execPath, [npmCli, 'run', 'echo-args', '--', ...allArgs.NpmPackageManager], { cwd: scriptDir, env: { ...process.env, SMOKE_OUT: pmOut }, encoding: 'utf8' });
            const got = fs.existsSync(pmOut) ? readJson(pmOut) : null;
            console.log(`DIAG direct node npm-cli.js run (no cmd shim, no cross-spawn): status=${direct.status} got=${JSON.stringify(got)} stdout=${JSON.stringify(direct.stdout)} stderr=${JSON.stringify(direct.stderr)}`);
        }
    }
    finish(`installed ${kind} callers (cross-spawn ${csVersion})`, true);
})();
