import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import fs from 'node:fs/promises';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import readline from 'node:readline';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const HOST_SCRIPT = path.join(REPO_ROOT, 'default', 'server-plugins', 'server-plugin-host.mjs');
const READY_PREFIX = 'TAURITAVERN_PLUGIN_HOST_READY:';

function sendHttpRequest(urlString, { method = 'GET', headers = {}, body } = {}) {
    const url = new URL(urlString);
    return new Promise((resolve, reject) => {
        const req = http.request(
            {
                hostname: url.hostname,
                port: url.port,
                path: `${url.pathname}${url.search}`,
                method,
                headers,
                agent: false,
            },
            (res) => {
                const chunks = [];
                res.on('data', (chunk) => chunks.push(chunk));
                res.on('end', () => {
                    const buffer = Buffer.concat(chunks);
                    resolve({
                        status: res.statusCode ?? 0,
                        headers: res.headers,
                        text: () => buffer.toString('utf8'),
                        json: () => JSON.parse(buffer.toString('utf8')),
                    });
                });
            },
        );
        req.on('error', reject);
        if (body !== undefined) {
            req.write(body);
        }
        req.end();
    });
}

async function startManagedHost({ pluginsDir, dataRoot, secret }) {
    const child = spawn(
        process.execPath,
        [HOST_SCRIPT, '--managed', '--watch-stdin', '--host', '127.0.0.1', '--port', '0'],
        {
            cwd: path.dirname(dataRoot),
            env: {
                ...process.env,
                TAURITAVERN_PLUGINS_DIR: pluginsDir,
                TAURITAVERN_DATA_ROOT: dataRoot,
                TAURITAVERN_USER_DIR: path.join(dataRoot, 'default-user'),
                TAURITAVERN_PLUGIN_SECRET: secret,
            },
            stdio: ['pipe', 'pipe', 'pipe'],
        },
    );

    const stderrChunks = [];
    child.stderr.on('data', (chunk) => stderrChunks.push(chunk.toString('utf8')));

    const ready = await new Promise((resolve, reject) => {
        const timeout = setTimeout(() => {
            child.kill();
            reject(new Error(`Timed out waiting for host ready.\n${stderrChunks.join('')}`));
        }, 15_000);

        const rl = readline.createInterface({ input: child.stdout });
        rl.on('line', (line) => {
            if (line.startsWith(READY_PREFIX)) {
                clearTimeout(timeout);
                rl.close();
                // Drain stdout until close so Windows pipe handles finish cleanly.
                child.stdout.resume();
                resolve(JSON.parse(line.slice(READY_PREFIX.length)));
            }
        });
        child.once('exit', (code) => {
            clearTimeout(timeout);
            rl.close();
            reject(new Error(`Host exited early (${code}).\n${stderrChunks.join('')}`));
        });
    });

    return { child, ready, stderrChunks };
}

test('server-plugin-host loads ESM/CJS plugins, supports Express-4 routes, enforces secret, and runs exit hooks', async () => {
    const tempRoot = await fs.mkdtemp(path.join(os.tmpdir(), 'tt-plugin-host-'));
    const dataRoot = path.join(tempRoot, 'data');
    const pluginsDir = path.join(dataRoot, 'plugins');
    const exitMarker = path.join(tempRoot, 'exit-called.txt');
    const assetFile = path.join(tempRoot, 'sample.txt');
    await fs.mkdir(pluginsDir, { recursive: true });
    await fs.writeFile(assetFile, 'file-payload', 'utf8');

    // 1. ESM directory plugin exercising params, wildcards, req.user, sendFile, redirect, and exit().
    const esmDir = path.join(pluginsDir, 'esm-demo');
    await fs.mkdir(esmDir, { recursive: true });
    await fs.writeFile(
        path.join(esmDir, 'package.json'),
        JSON.stringify({ name: 'esm-demo', type: 'module', main: 'index.js' }),
    );
    await fs.writeFile(
        path.join(esmDir, 'index.js'),
        `
import fs from 'node:fs';
export const info = { id: 'esm-demo', name: 'ESM Demo', description: 'ESM test plugin' };
export async function init(router) {
    console.log('[esm-demo] init log must not corrupt stdout handshake');
    router.get('/health', (req, res) => {
        res.json({
            ok: true,
            admin: !!req.user?.profile?.admin,
            charactersDir: req.user?.directories?.characters,
            extensionsDir: req.user?.directories?.extensions,
        });
    });
    router.get('/proxy/:host/*', (req, res) => {
        res.json({ host: req.params.host, tail: req.params[0], query: req.query });
    });
    router.post('/echo', (req, res) => {
        res.status(201).set('X-Mode', 'echo').json({ body: req.body });
    });
    router.get('/file', (req, res) => {
        res.sendFile(${JSON.stringify(assetFile)});
    });
    router.get('/redir', (req, res) => {
        res.redirect(307, '/target');
    });
}
export async function exit() {
    fs.writeFileSync(${JSON.stringify(exitMarker)}, 'exited');
}
`,
    );

    // 2. CJS single-file plugin.
    await fs.writeFile(
        path.join(pluginsDir, 'cjs-demo.cjs'),
        `
module.exports = {
    info: { id: 'cjs-demo', name: 'CJS Demo' },
    init(router) {
        router.get('/ping', (req, res) => res.type('txt').send('pong'));
    },
};
`,
    );

    // 3. Broken plugin must be isolated without blocking healthy plugins.
    await fs.writeFile(
        path.join(pluginsDir, 'broken.mjs'),
        `export const info = { id: 'broken', name: 'Broken' }; export function init() { throw new Error('boom'); }`,
    );

    const secret = 'test-secret-token-12345';
    const { child, ready } = await startManagedHost({ pluginsDir, dataRoot, secret });
    const baseUrl = `http://${ready.host}:${ready.port}`;

    try {
        assert.equal(ready.ready, true);
        assert.deepEqual(
            ready.plugins.map((plugin) => plugin.id).sort(),
            ['cjs-demo', 'esm-demo'],
        );
        assert.equal(ready.errors.length, 1);
        assert.equal(ready.errors[0].folder, 'broken.mjs');

        // Missing secret is rejected.
        const forbidden = await sendHttpRequest(`${baseUrl}/api/plugins/esm-demo/health`);
        assert.equal(forbidden.status, 403);

        const headers = { 'x-tauritavern-plugin-secret': secret };

        // Internal status endpoint.
        const statusResp = await sendHttpRequest(`${baseUrl}/__tt_plugin_host__/status`, { headers });
        assert.equal(statusResp.status, 200);
        const statusJson = statusResp.json();
        assert.equal(statusJson.ok, true);
        assert.equal(statusJson.plugins.length, 2);

        // req.user profile & directories.
        const healthResp = await sendHttpRequest(`${baseUrl}/api/plugins/esm-demo/health`, { headers });
        assert.equal(healthResp.status, 200);
        const health = healthResp.json();
        assert.equal(health.ok, true);
        assert.equal(health.admin, true);
        assert.equal(health.charactersDir, path.join(dataRoot, 'default-user', 'characters'));
        assert.equal(health.extensionsDir, path.join(dataRoot, 'default-user', 'extensions'));

        // Express-4 :param + /* wildcard + repeated query params.
        const proxyResp = await sendHttpRequest(
            `${baseUrl}/api/plugins/esm-demo/proxy/cdn.example/img/a%20b.png?tag=1&tag=2`,
            { headers },
        );
        assert.equal(proxyResp.status, 200);
        assert.deepEqual(proxyResp.json(), {
            host: 'cdn.example',
            tail: 'img/a b.png',
            query: { tag: ['1', '2'] },
        });

        // POST JSON body + custom response header.
        const echoResp = await sendHttpRequest(`${baseUrl}/api/plugins/esm-demo/echo`, {
            method: 'POST',
            headers: { ...headers, 'content-type': 'application/json' },
            body: JSON.stringify({ hello: 'world' }),
        });
        assert.equal(echoResp.status, 201);
        assert.equal(echoResp.headers['x-mode'], 'echo');
        assert.deepEqual(echoResp.json(), { body: { hello: 'world' } });

        // res.sendFile + HEAD support.
        const fileResp = await sendHttpRequest(`${baseUrl}/api/plugins/esm-demo/file`, { headers });
        assert.equal(fileResp.status, 200);
        assert.equal(fileResp.text(), 'file-payload');

        const headResp = await sendHttpRequest(`${baseUrl}/api/plugins/esm-demo/file`, {
            method: 'HEAD',
            headers,
        });
        assert.equal(headResp.status, 200);
        assert.equal(headResp.headers['content-length'], '12');
        assert.equal(headResp.text(), '');

        // res.redirect without following.
        const redirResp = await sendHttpRequest(`${baseUrl}/api/plugins/esm-demo/redir`, {
            headers,
        });
        assert.equal(redirResp.status, 307);
        assert.equal(redirResp.headers.location, '/target');

        // CJS plugin.
        const cjsResp = await sendHttpRequest(`${baseUrl}/api/plugins/cjs-demo/ping`, { headers });
        assert.equal(cjsResp.status, 200);
        assert.equal(cjsResp.text(), 'pong');

        // Closing stdin triggers graceful shutdown and plugin exit() hooks.
        const closed = new Promise((resolve) => child.once('close', (code) => resolve(code)));
        child.stdin.end();
        const code = await closed;
        assert.equal(code, 0);
        assert.equal(await fs.readFile(exitMarker, 'utf8'), 'exited');
    } finally {
        if (child.exitCode === null) {
            child.kill();
        }
        await fs.rm(tempRoot, { recursive: true, force: true });
    }
});
