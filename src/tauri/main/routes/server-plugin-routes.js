import { streamResponse, toRequest } from '../http-utils.js';
import { encodeIpcByteBody } from '../services/files/ipc-byte-body.js';
import { createByteStreamService } from '../services/files/byte-stream-service.js';

const REQUEST_HEADER = 'server-plugin-request';

/**
 * Upstream SillyTavern server plugin endpoints (`/api/plugins/<plugin-id>/...`).
 * Forwarded through the host's configured server plugin runtime (local Node.js on
 * desktop or a remote plugin host on mobile/desktop). Returns `null` when server
 * plugins are disabled so the router answers the standard unsupported-endpoint 404.
 */
export function registerServerPluginRoutes(router, context) {
    const { createByteStream } = createByteStreamService({
        invoke: (...args) => context.invokeTransport(...args),
    });

    router.all('/api/plugins/*', async ({ url, input, init }) => {
        const request = toRequest(url, input, init);
        const { body, headers } = encodeIpcByteBody(new Uint8Array(await request.arrayBuffer()));
        const metadata = {
            method: request.method,
            pathAndQuery: `${url.pathname}${url.search}`,
            headers: [...request.headers],
        };
        const response = await context.invokeTransport('send_server_plugin_request', body, {
            headers: {
                ...headers,
                [REQUEST_HEADER]: encodeURIComponent(JSON.stringify(metadata)),
            },
        });

        if (!response.handled) {
            return null;
        }

        const responseInit = {
            status: response.status,
            statusText: response.statusText,
            headers: response.headers,
        };
        return response.rid === null
            ? new Response(null, responseInit)
            : streamResponse(createByteStream(response.rid), responseInit);
    }, { body: 'none' });
}
