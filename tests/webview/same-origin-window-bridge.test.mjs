import { expect, onTestFinished, test } from '@rstest/core';
import { frontendText, importFrontend } from '../helpers/frontend.mjs';
import { installHostIdentity } from '../helpers/host-identity.mjs';

const bridgeScript = await frontendText('tauri/main/compat/same-origin-window-bridge.js');
const { installSameOriginWindowPatches, SAME_ORIGIN_WINDOW_ATTACH_KEY } = await importFrontend('tauri/main/compat/same-origin-windows.js');
const { createInterceptors } = await importFrontend('tauri/main/interceptors.js');
const { createDownloadBridge } = await importFrontend('tauri/main/download-bridge.js');
const { jsonResponse, toRequest, toUrl } = await importFrontend('tauri/main/http-utils.js');
const { deliverBlob } = await importFrontend('scripts/file-export.js');

test('document-start bridge patches same-origin frames and nested frames before inline scripts run', async () => {
    const routed = [];
    const interceptors = createInterceptors({
        originalFetch: window.fetch.bind(window),
        canHandleRequest: (url) => url.origin === window.location.origin && url.pathname.startsWith('/api/'),
        toUrl,
        routeRequest: async (url) => {
            routed.push(url.pathname);
            return jsonResponse({ ok: true, path: url.pathname });
        },
    });
    const downloadBridge = createDownloadBridge({
        deliverBlob: async () => ({ delivered: true }),
        deliverRemoteFile: async () => ({ delivered: true }),
    });

    const previousAttach = window[SAME_ORIGIN_WINDOW_ATTACH_KEY];
    const previousOpen = window.open;
    onTestFinished(() => {
        if (previousAttach === undefined) {
            delete window[SAME_ORIGIN_WINDOW_ATTACH_KEY];
        } else {
            window[SAME_ORIGIN_WINDOW_ATTACH_KEY] = previousAttach;
        }
        window.open = previousOpen;
    });

    installSameOriginWindowPatches(interceptors, downloadBridge);

    // Simulates native WebView document-start injection before the frame's own script executes.
    const iframe = document.createElement('iframe');
    iframe.srcdoc = `<!doctype html><script>${bridgeScript}</script><script>
        window.__earlyResult = Promise.all([
            fetch('/api/settings/get').then(r => r.json()),
            fetch(new URL('/api/characters/all', window.origin)).then(r => r.json()),
        ]);
    </script>`;
    document.body.append(iframe);
    onTestFinished(() => iframe.remove());

    await new Promise((resolve) => iframe.addEventListener('load', resolve, { once: true }));
    const results = await iframe.contentWindow.__earlyResult;
    expect(results).toEqual([
        { ok: true, path: '/api/settings/get' },
        { ok: true, path: '/api/characters/all' },
    ]);
    expect(routed).toEqual(['/api/settings/get', '/api/characters/all']);

    // Nested same-origin iframe inside the child frame walks up to the host attach hook.
    const nested = iframe.contentDocument.createElement('iframe');
    nested.srcdoc = `<!doctype html><script>${bridgeScript}</script><script>
        window.__nestedResult = fetch('/api/ping').then(r => r.json());
    </script>`;
    iframe.contentDocument.body.append(nested);
    await new Promise((resolve) => nested.addEventListener('load', resolve, { once: true }));
    expect(await nested.contentWindow.__nestedResult).toEqual({ ok: true, path: '/api/ping' });

    // Sandboxed iframe without allow-same-origin does not throw or access the host attach hook.
    const sandboxed = document.createElement('iframe');
    sandboxed.setAttribute('sandbox', 'allow-scripts');
    sandboxed.srcdoc = `<!doctype html><script>${bridgeScript} parent.postMessage('sandbox-ok', '*');</script>`;
    const sandboxedOk = new Promise((resolve) => {
        const onMessage = (event) => {
            if (event.data === 'sandbox-ok') {
                window.removeEventListener('message', onMessage);
                resolve(true);
            }
        };
        window.addEventListener('message', onMessage);
    });
    document.body.append(sandboxed);
    onTestFinished(() => sandboxed.remove());
    expect(await sandboxedOk).toBe(true);
});

test('cross-realm Blob export and FormData proxy requests preserve binary bytes', async () => {
    onTestFinished(installHostIdentity());
    const iframe = document.createElement('iframe');
    document.body.append(iframe);
    onTestFinished(() => iframe.remove());
    const frame = iframe.contentWindow;

    // Cross-realm FormData + Headers into toRequest (used by /proxy/*).
    const form = new frame.FormData();
    form.append('card', new frame.File([new frame.Uint8Array([137, 80, 78, 71])], 'card.png', { type: 'image/png' }));
    const request = toRequest(
        new URL('/proxy/https://api.example.com/upload', window.location.origin),
        '/proxy/https://api.example.com/upload',
        { method: 'POST', headers: new frame.Headers({ 'x-origin-test': 'child' }), body: form },
    );
    expect(request.headers.get('x-origin-test')).toBe('child');
    const multipart = await request.formData();
    expect([...new Uint8Array(await multipart.get('card').arrayBuffer())]).toEqual([137, 80, 78, 71]);

    // Cross-realm Blob into deliverBlob (used by download-bridge from iframes/child windows).
    const stagedChunks = [];
    const previousAbi = window.__TAURITAVERN__;
    const previousTauri = window.__TAURI__;
    onTestFinished(() => {
        window.__TAURITAVERN__ = previousAbi;
        window.__TAURI__ = previousTauri;
    });
    const invoke = async (command, args) => {
        if (command === 'stage_file_begin') return { file_path: 'staged.png', chunk_size: 1024 };
        if (command === 'stage_file_chunk') {
            stagedChunks.push([...args]);
            return args.byteLength;
        }
        if (command === 'stage_file_finish') return null;
        if (command === 'deliver_staged_file') return { delivered: true, fileName: args.fileName };
        throw new Error(`Unexpected command: ${command}`);
    };
    window.__TAURITAVERN__ = { invoke: { safeInvoke: invoke } };
    window.__TAURI__ = { core: { invoke } };

    const crossRealmBlob = new frame.Blob([new frame.Uint8Array([1, 2, 3, 4])], { type: 'image/png' });
    expect(crossRealmBlob).not.toBeInstanceOf(Blob);
    const result = await deliverBlob(crossRealmBlob, 'export.png');
    expect(result).toEqual({ delivered: true, fileName: 'export.png' });
    expect(stagedChunks).toEqual([[1, 2, 3, 4]]);
});
