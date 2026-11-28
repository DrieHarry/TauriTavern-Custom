import assert from 'node:assert/strict';
import test from 'node:test';

import { installHostIdentity } from './helpers/host-identity.mjs';
import { createRouteRegistry } from '../src/tauri/main/router.js';
import { registerServerPluginRoutes } from '../src/tauri/main/routes/server-plugin-routes.js';
import { registerSystemRoutes } from '../src/tauri/main/routes/system-routes.js';

function createHarness(invokeTransport) {
    const router = createRouteRegistry();
    registerSystemRoutes(router, {}, { jsonResponse: () => new Response('{}') });
    registerServerPluginRoutes(router, { invokeTransport });
    return router;
}

test('/api/plugins/* forwards method, query, headers, and binary body and streams response', async (t) => {
    t.after(installHostIdentity());
    const calls = [];
    const chunks = [new Uint8Array([0x89, 0x50]), new Uint8Array([0x4e, 0x47])];

    const router = createHarness(async (command, payload, options) => {
        calls.push({ command, payload, options });
        if (command === 'send_server_plugin_request') {
            return {
                handled: true,
                status: 201,
                statusText: 'Created',
                headers: [
                    ['content-type', 'image/png'],
                    ['x-plugin', 'cl-helper'],
                ],
                rid: 7,
            };
        }
        if (command === 'read_bytes') {
            return chunks.shift() ?? new Uint8Array(0);
        }
        if (command === 'plugin:resources|close') {
            return null;
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    const url = new URL('http://tauri.localhost/api/plugins/cl-helper/avatar-thumb/foo.png?s=256');
    const response = await router.handle({
        method: 'POST',
        path: url.pathname,
        url,
        input: url.href,
        init: {
            method: 'POST',
            headers: {
                'content-type': 'application/json',
                'x-test': '1',
            },
            body: JSON.stringify({ ok: true }),
        },
    });

    assert.equal(response.status, 201);
    assert.equal(response.headers.get('content-type'), 'image/png');
    assert.equal(response.headers.get('x-plugin'), 'cl-helper');
    assert.deepEqual(new Uint8Array(await response.arrayBuffer()), new Uint8Array([0x89, 0x50, 0x4e, 0x47]));

    const sendCall = calls.find((entry) => entry.command === 'send_server_plugin_request');
    assert.ok(sendCall);
    const meta = JSON.parse(decodeURIComponent(sendCall.options.headers['server-plugin-request']));
    assert.equal(meta.method, 'POST');
    assert.equal(meta.pathAndQuery, '/api/plugins/cl-helper/avatar-thumb/foo.png?s=256');
    assert.deepEqual(
        new TextDecoder().decode(sendCall.payload),
        '{"ok":true}',
    );
});

test('/api/plugins/* returns null when server plugins are disabled', async (t) => {
    t.after(installHostIdentity());
    const router = createHarness(async (command) => {
        assert.equal(command, 'send_server_plugin_request');
        return {
            handled: false,
            status: 404,
            statusText: 'Not Found',
            headers: [],
            rid: null,
        };
    });

    const url = new URL('http://tauri.localhost/api/plugins/cl-helper/health');
    const response = await router.handle({
        method: 'GET',
        path: url.pathname,
        url,
        input: url.href,
        init: { method: 'GET' },
    });

    assert.equal(response, null);
});
