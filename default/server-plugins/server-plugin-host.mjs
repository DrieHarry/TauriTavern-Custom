#!/usr/bin/env node
/**
 * TauriTavern SillyTavern-compatible Server Plugin Host.
 *
 * Zero external npm dependencies (Node.js >= 20 built-ins only).
 * Runs either:
 *   1. Managed by TauriTavern Desktop (`--managed --watch-stdin`, bound to `127.0.0.1:0`
 *      with a per-launch `X-TauriTavern-Plugin-Secret` header), or
 *   2. Standalone (e.g. in Android Termux or on a LAN PC):
 *      `node server-plugin-host.mjs --plugins ./plugins --data-root ./data --port 8123`
 */

import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { pathToFileURL } from 'node:url';

const READY_PREFIX = 'TAURITAVERN_PLUGIN_HOST_READY:';
const INTERNAL_STATUS_PATH = '/__tt_plugin_host__/status';
const PLUGINS_MOUNT_PREFIX = '/api/plugins/';
const SECRET_HEADER = 'x-tauritavern-plugin-secret';
const MAX_BODY_BYTES = 100 * 1024 * 1024;
const EXIT_HOOK_TIMEOUT_MS = 3000;

const MIME_TYPES = {
    '.avif': 'image/avif',
    '.bin': 'application/octet-stream',
    '.bmp': 'image/bmp',
    '.cjs': 'text/javascript; charset=utf-8',
    '.css': 'text/css; charset=utf-8',
    '.gif': 'image/gif',
    '.htm': 'text/html; charset=utf-8',
    '.html': 'text/html; charset=utf-8',
    '.ico': 'image/x-icon',
    '.jpeg': 'image/jpeg',
    '.jpg': 'image/jpeg',
    '.js': 'text/javascript; charset=utf-8',
    '.json': 'application/json; charset=utf-8',
    '.mjs': 'text/javascript; charset=utf-8',
    '.mp3': 'audio/mpeg',
    '.mp4': 'video/mp4',
    '.ogg': 'audio/ogg',
    '.pdf': 'application/pdf',
    '.png': 'image/png',
    '.svg': 'image/svg+xml',
    '.txt': 'text/plain; charset=utf-8',
    '.wasm': 'application/wasm',
    '.wav': 'audio/wav',
    '.webm': 'video/webm',
    '.webp': 'image/webp',
    '.xml': 'application/xml; charset=utf-8',
    '.zip': 'application/zip',
};

const SHORT_CONTENT_TYPES = {
    bin: 'application/octet-stream',
    css: 'text/css; charset=utf-8',
    gif: 'image/gif',
    html: 'text/html; charset=utf-8',
    jpeg: 'image/jpeg',
    jpg: 'image/jpeg',
    js: 'text/javascript; charset=utf-8',
    json: 'application/json; charset=utf-8',
    png: 'image/png',
    svg: 'image/svg+xml',
    text: 'text/plain; charset=utf-8',
    txt: 'text/plain; charset=utf-8',
    webp: 'image/webp',
    xml: 'application/xml; charset=utf-8',
};

function parseArgs(argv) {
    const options = {
        pluginsDir: process.env.TAURITAVERN_PLUGINS_DIR || path.resolve(process.cwd(), 'plugins'),
        dataRoot: process.env.TAURITAVERN_DATA_ROOT || path.resolve(process.cwd(), 'data'),
        userDir: process.env.TAURITAVERN_USER_DIR || '',
        host: process.env.TAURITAVERN_PLUGIN_HOST || '127.0.0.1',
        port: Number.parseInt(process.env.TAURITAVERN_PLUGIN_PORT || '0', 10),
        secret: process.env.TAURITAVERN_PLUGIN_SECRET || '',
        managed: process.env.TAURITAVERN_PLUGIN_MANAGED === '1',
        watchStdin: process.env.TAURITAVERN_WATCH_STDIN === '1',
    };

    for (let index = 0; index < argv.length; index += 1) {
        const arg = argv[index];
        const next = () => {
            if (index + 1 >= argv.length) {
                throw new Error(`Missing value for ${arg}`);
            }
            index += 1;
            return argv[index];
        };

        switch (arg) {
            case '--plugins':
                options.pluginsDir = path.resolve(next());
                break;
            case '--data-root':
                options.dataRoot = path.resolve(next());
                break;
            case '--user-dir':
                options.userDir = path.resolve(next());
                break;
            case '--host':
                options.host = next();
                break;
            case '--port':
                options.port = Number.parseInt(next(), 10);
                break;
            case '--secret':
                options.secret = next();
                break;
            case '--managed':
                options.managed = true;
                break;
            case '--watch-stdin':
                options.watchStdin = true;
                break;
            case '--help':
            case '-h':
                process.stdout.write(
                    'Usage: node server-plugin-host.mjs [--plugins <dir>] [--data-root <dir>] [--user-dir <dir>] [--host 127.0.0.1] [--port 8123] [--secret <token>]\n',
                );
                process.exit(0);
                break;
            default:
                throw new Error(`Unknown argument: ${arg}`);
        }
    }

    if (!Number.isInteger(options.port) || options.port < 0 || options.port > 65535) {
        throw new Error(`Invalid port: ${options.port}`);
    }

    if (!options.userDir) {
        options.userDir = path.join(options.dataRoot, 'default-user');
    }

    return options;
}

function redirectConsoleToStderr() {
    const writeStderr = (...args) => {
        const line = args
            .map((value) => (typeof value === 'string' ? value : String(value)))
            .join(' ');
        process.stderr.write(`${line}\n`);
    };
    console.log = writeStderr;
    console.info = writeStderr;
    console.debug = writeStderr;
}

function buildUserDirectories(userDir) {
    return {
        root: userDir,
        thumbnails: path.join(userDir, 'thumbnails'),
        thumbnailsBg: path.join(userDir, 'thumbnails', 'bg'),
        thumbnailsAvatar: path.join(userDir, 'thumbnails', 'avatar'),
        thumbnailsPersona: path.join(userDir, 'thumbnails', 'persona'),
        worlds: path.join(userDir, 'worlds'),
        user: path.join(userDir, 'user'),
        avatars: path.join(userDir, 'User Avatars'),
        userImages: path.join(userDir, 'user', 'images'),
        groups: path.join(userDir, 'groups'),
        groupChats: path.join(userDir, 'group chats'),
        chats: path.join(userDir, 'chats'),
        characters: path.join(userDir, 'characters'),
        backgrounds: path.join(userDir, 'backgrounds'),
        novelAI_Settings: path.join(userDir, 'NovelAI Settings'),
        koboldAI_Settings: path.join(userDir, 'KoboldAI Settings'),
        openAI_Settings: path.join(userDir, 'OpenAI Settings'),
        textGen_Settings: path.join(userDir, 'TextGen Settings'),
        themes: path.join(userDir, 'themes'),
        extensions: path.join(userDir, 'extensions'),
        movingUI: path.join(userDir, 'movingUI'),
        instruct: path.join(userDir, 'instruct'),
        context: path.join(userDir, 'context'),
        quickreplies: path.join(userDir, 'QuickReplies'),
        assets: path.join(userDir, 'assets'),
        comfyWorkflows: path.join(userDir, 'user', 'workflows'),
        files: path.join(userDir, 'user', 'files'),
        vectors: path.join(userDir, 'vectors'),
        backups: path.join(userDir, 'backups'),
        sysprompt: path.join(userDir, 'sysprompt'),
        reasoning: path.join(userDir, 'reasoning'),
        settings: path.join(userDir, 'settings.json'),
        secrets: path.join(userDir, 'secrets.json'),
    };
}

function safeDecodeURIComponent(value) {
    try {
        return decodeURIComponent(value);
    } catch {
        return value;
    }
}

function escapeRegExp(text) {
    return text.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
}

function compileSinglePathPattern(pattern, { prefix = false } = {}) {
    if (pattern instanceof RegExp) {
        return {
            match(pathname) {
                const hit = pattern.exec(pathname);
                if (!hit) return null;
                const params = {};
                for (let i = 1; i < hit.length; i += 1) {
                    if (hit[i] !== undefined) {
                        params[i - 1] = safeDecodeURIComponent(hit[i]);
                    }
                }
                if (hit.groups) {
                    for (const [key, value] of Object.entries(hit.groups)) {
                        if (value !== undefined) {
                            params[key] = safeDecodeURIComponent(value);
                        }
                    }
                }
                return { params, matchedLength: hit[0].length };
            },
        };
    }

    const raw = String(pattern || '/');
    if (prefix && (raw === '/' || raw === '')) {
        return {
            match() {
                return { params: {}, matchedLength: 0 };
            },
        };
    }

    const normalized = raw.startsWith('/') ? raw : `/${raw}`;
    const trimmed = normalized.length > 1 ? normalized.replace(/\/+$/, '') : normalized;

    const keys = [];
    let wildcardIndex = 0;
    let regexSource = '^';
    let cursor = 0;

    while (cursor < trimmed.length) {
        const ch = trimmed[cursor];
        if (ch === '*') {
            keys.push(String(wildcardIndex));
            wildcardIndex += 1;
            regexSource += '(.*)';
            cursor += 1;
            continue;
        }
        if (ch === ':') {
            const nameMatch = /^:([A-Za-z0-9_]+)(\?)?/.exec(trimmed.slice(cursor));
            if (nameMatch) {
                const [, name, optional] = nameMatch;
                keys.push(name);
                if (optional && regexSource.endsWith('\\/')) {
                    regexSource = `${regexSource.slice(0, -2)}(?:\\/([^/]+))?`;
                } else if (optional) {
                    regexSource += '([^/]*)?';
                } else {
                    regexSource += '([^/]+)';
                }
                cursor += nameMatch[0].length;
                continue;
            }
        }
        regexSource += escapeRegExp(ch);
        cursor += 1;
    }

    if (prefix) {
        regexSource += '(?=/|$)';
    } else if (trimmed === '/') {
        regexSource += '\\/?$';
    } else {
        regexSource += '\\/?$';
    }

    const regex = new RegExp(regexSource);
    return {
        match(pathname) {
            const hit = regex.exec(pathname);
            if (!hit) return null;
            const params = {};
            for (let i = 0; i < keys.length; i += 1) {
                const value = hit[i + 1];
                if (value !== undefined) {
                    params[keys[i]] = safeDecodeURIComponent(value);
                }
            }
            return { params, matchedLength: hit[0].length };
        },
    };
}

function compilePathPattern(pattern, options) {
    if (Array.isArray(pattern)) {
        const matchers = pattern.map((entry) => compileSinglePathPattern(entry, options));
        return {
            match(pathname) {
                for (const matcher of matchers) {
                    const hit = matcher.match(pathname);
                    if (hit) return hit;
                }
                return null;
            },
        };
    }
    return compileSinglePathPattern(pattern, options);
}

function flattenHandlers(args) {
    const out = [];
    for (const item of args) {
        if (Array.isArray(item)) {
            out.push(...flattenHandlers(item));
        } else if (typeof item === 'function') {
            out.push(item);
        } else if (item && typeof item.handle === 'function') {
            out.push((req, res, next) => item.handle(req, res, next));
        }
    }
    return out;
}

function createRouter() {
    const layers = [];

    function router(req, res, next) {
        router.handle(req, res, next);
    }

    router.stack = layers;

    function addRoute(method, pathPattern, handlers) {
        const flat = flattenHandlers(handlers);
        if (flat.length === 0) return router;
        layers.push({
            kind: 'route',
            method,
            matcher: compilePathPattern(pathPattern, { prefix: false }),
            handlers: flat,
        });
        return router;
    }

    router.use = function use(first, ...rest) {
        let pathPattern = '/';
        let rawHandlers = [first, ...rest];
        if (
            typeof first === 'string'
            || first instanceof RegExp
            || (Array.isArray(first) && first.every((item) => typeof item === 'string' || item instanceof RegExp))
        ) {
            pathPattern = first;
            rawHandlers = rest;
        }
        const flat = flattenHandlers(rawHandlers);
        if (flat.length === 0) return router;
        layers.push({
            kind: 'middleware',
            method: null,
            matcher: compilePathPattern(pathPattern, { prefix: true }),
            handlers: flat,
        });
        return router;
    };

    for (const method of ['get', 'post', 'put', 'patch', 'delete', 'head', 'options', 'all']) {
        router[method] = function register(pathPattern, ...handlers) {
            return addRoute(method === 'all' ? null : method.toUpperCase(), pathPattern, handlers);
        };
    }

    router.route = function route(pathPattern) {
        const chain = {};
        for (const method of ['get', 'post', 'put', 'patch', 'delete', 'head', 'options', 'all']) {
            chain[method] = (...handlers) => {
                router[method](pathPattern, ...handlers);
                return chain;
            };
        }
        return chain;
    };

    router.handle = function handle(req, res, done) {
        let layerIndex = 0;

        function nextLayer(err) {
            if (err === 'router') {
                return done();
            }
            if (res.writableEnded) {
                return;
            }

            while (layerIndex < layers.length) {
                const layer = layers[layerIndex];
                layerIndex += 1;

                if (layer.kind === 'route') {
                    if (err) continue;
                    const reqMethod = (req.method || 'GET').toUpperCase();
                    if (layer.method !== null && layer.method !== reqMethod) {
                        if (!(reqMethod === 'HEAD' && layer.method === 'GET')) {
                            continue;
                        }
                    }
                }

                const match = layer.matcher.match(req.path);
                if (!match) {
                    continue;
                }

                const prevParams = req.params;
                const prevUrl = req.url;
                const prevPath = req.path;
                const prevBaseUrl = req.baseUrl;

                req.params = { ...prevParams, ...match.params };

                if (layer.kind === 'middleware' && match.matchedLength > 0) {
                    const matchedPrefix = prevPath.slice(0, match.matchedLength).replace(/\/+$/, '');
                    const remainderPath = prevPath.slice(match.matchedLength) || '/';
                    const queryIndex = prevUrl.indexOf('?');
                    const search = queryIndex >= 0 ? prevUrl.slice(queryIndex) : '';
                    req.baseUrl = `${prevBaseUrl}${matchedPrefix}`;
                    req.path = remainderPath.startsWith('/') ? remainderPath : `/${remainderPath}`;
                    req.url = `${req.path}${search}`;
                }

                return runLayerHandlers(layer.handlers, err, req, res, (nextErr) => {
                    req.params = prevParams;
                    req.url = prevUrl;
                    req.path = prevPath;
                    req.baseUrl = prevBaseUrl;
                    nextLayer(nextErr === 'route' ? undefined : nextErr);
                });
            }

            return done(err);
        }

        nextLayer();
    };

    return router;
}

function runLayerHandlers(handlers, initialErr, req, res, done) {
    let index = 0;

    function step(err) {
        if (err === 'route' || err === 'router') {
            return done(err);
        }
        if (res.writableEnded) {
            return;
        }

        while (index < handlers.length) {
            const fn = handlers[index];
            index += 1;

            const isErrorHandler = fn.length >= 4;
            if (err && !isErrorHandler) {
                continue;
            }
            if (!err && isErrorHandler) {
                continue;
            }

            let called = false;
            const next = (nextErr) => {
                if (called) return;
                called = true;
                step(nextErr);
            };

            try {
                const result = err ? fn(err, req, res, next) : fn(req, res, next);
                if (result && typeof result.then === 'function') {
                    result.then(
                        () => {},
                        (rejection) => next(rejection instanceof Error ? rejection : new Error(String(rejection))),
                    );
                }
            } catch (thrown) {
                next(thrown instanceof Error ? thrown : new Error(String(thrown)));
            }
            return;
        }

        done(err);
    }

    step(initialErr);
}

function parseQueryString(search) {
    const query = {};
    if (!search || search === '?') {
        return query;
    }
    const params = new URLSearchParams(search);
    for (const [key, value] of params.entries()) {
        if (Object.hasOwn(query, key)) {
            if (Array.isArray(query[key])) {
                query[key].push(value);
            } else {
                query[key] = [query[key], value];
            }
        } else {
            query[key] = value;
        }
    }
    return query;
}

function shouldParseBody(req) {
    const method = (req.method || 'GET').toUpperCase();
    if (method === 'GET' || method === 'HEAD') {
        return false;
    }
    const contentType = String(req.headers['content-type'] || '').toLowerCase();
    const mime = contentType.split(';', 1)[0].trim();
    return mime === 'application/json'
        || mime.endsWith('+json')
        || mime === 'application/x-www-form-urlencoded'
        || mime.startsWith('text/');
}

function readRequestBuffer(req) {
    return new Promise((resolve, reject) => {
        const chunks = [];
        let total = 0;
        let settled = false;

        req.on('data', (chunk) => {
            if (settled) return;
            total += chunk.length;
            if (total > MAX_BODY_BYTES) {
                settled = true;
                const error = new Error('Request entity too large');
                error.statusCode = 413;
                reject(error);
                req.resume();
                return;
            }
            chunks.push(chunk);
        });
        req.on('end', () => {
            if (settled) return;
            settled = true;
            resolve(Buffer.concat(chunks, total));
        });
        req.on('error', (error) => {
            if (settled) return;
            settled = true;
            reject(error);
        });
    });
}

async function parseRequestBody(req) {
    if (!shouldParseBody(req)) {
        req.body = {};
        return;
    }

    const raw = await readRequestBuffer(req);
    req.rawBody = raw;
    const contentType = String(req.headers['content-type'] || '').toLowerCase();
    const mime = contentType.split(';', 1)[0].trim();

    if (mime === 'application/json' || mime.endsWith('+json')) {
        const text = raw.toString('utf8').trim();
        if (!text) {
            req.body = {};
            return;
        }
        try {
            req.body = JSON.parse(text);
        } catch (error) {
            const parseError = new Error(`Invalid JSON body: ${error.message}`);
            parseError.statusCode = 400;
            throw parseError;
        }
        return;
    }

    if (mime === 'application/x-www-form-urlencoded') {
        req.body = parseQueryString(raw.toString('utf8'));
        return;
    }

    req.body = raw.toString('utf8');
}

function decorateRequest(req, { originalUrl, baseUrl, relativePath, search, user }) {
    req.originalUrl = originalUrl;
    req.baseUrl = baseUrl;
    req.path = relativePath;
    req.url = `${relativePath}${search}`;
    req.query = parseQueryString(search);
    req.params = {};
    req.user = user;
    req.protocol = 'http';
    req.secure = false;
    req.ip = req.socket?.remoteAddress || '127.0.0.1';
    req.hostname = String(req.headers.host || '127.0.0.1').split(':', 1)[0];
    req.get = function getHeader(name) {
        const lower = String(name || '').toLowerCase();
        if (lower === 'referer' || lower === 'referrer') {
            return req.headers.referrer || req.headers.referer;
        }
        return req.headers[lower];
    };
    req.header = req.get;
}

function decorateResponse(req, res) {
    res.locals = {};

    res.status = function status(code) {
        res.statusCode = code;
        return res;
    };

    res.set = function set(field, value) {
        if (field && typeof field === 'object') {
            for (const [key, val] of Object.entries(field)) {
                res.setHeader(key, val);
            }
        } else if (typeof field === 'string' && value !== undefined) {
            res.setHeader(field, value);
        }
        return res;
    };
    res.header = res.set;

    res.get = function get(field) {
        return res.getHeader(field);
    };

    res.append = function append(field, value) {
        const previous = res.getHeader(field);
        if (previous === undefined) {
            res.setHeader(field, value);
        } else if (Array.isArray(previous)) {
            res.setHeader(field, previous.concat(value));
        } else {
            res.setHeader(field, [String(previous), ...(Array.isArray(value) ? value : [value])]);
        }
        return res;
    };

    res.type = function type(value) {
        const raw = String(value || '').trim();
        const normalized = raw.includes('/')
            ? raw
            : SHORT_CONTENT_TYPES[raw.replace(/^\./, '').toLowerCase()]
                || MIME_TYPES[raw.startsWith('.') ? raw.toLowerCase() : `.${raw.toLowerCase()}`]
                || 'application/octet-stream';
        res.setHeader('Content-Type', normalized);
        return res;
    };
    res.contentType = res.type;

    res.send = function send(body) {
        let payload = body;
        if (payload === undefined || payload === null) {
            payload = Buffer.alloc(0);
        } else if (Buffer.isBuffer(payload)) {
            if (!res.getHeader('Content-Type')) {
                res.setHeader('Content-Type', 'application/octet-stream');
            }
        } else if (payload instanceof Uint8Array) {
            payload = Buffer.from(payload.buffer, payload.byteOffset, payload.byteLength);
            if (!res.getHeader('Content-Type')) {
                res.setHeader('Content-Type', 'application/octet-stream');
            }
        } else if (typeof payload === 'string') {
            if (!res.getHeader('Content-Type')) {
                res.setHeader('Content-Type', 'text/html; charset=utf-8');
            }
            payload = Buffer.from(payload, 'utf8');
        } else {
            return res.json(payload);
        }

        if (res.statusCode === 204 || res.statusCode === 304) {
            res.removeHeader('Content-Type');
            res.removeHeader('Content-Length');
            res.removeHeader('Transfer-Encoding');
            res.end();
            return res;
        }

        if (!res.getHeader('Content-Length')) {
            res.setHeader('Content-Length', String(payload.byteLength));
        }

        if ((req.method || 'GET').toUpperCase() === 'HEAD') {
            res.end();
            return res;
        }

        res.end(payload);
        return res;
    };

    res.json = function json(value) {
        const text = JSON.stringify(value);
        if (!res.getHeader('Content-Type')) {
            res.setHeader('Content-Type', 'application/json; charset=utf-8');
        }
        return res.send(text === undefined ? 'null' : text);
    };

    res.sendStatus = function sendStatus(code) {
        const message = http.STATUS_CODES[code] || String(code);
        res.statusCode = code;
        res.type('txt');
        return res.send(message);
    };

    res.redirect = function redirect(first, second) {
        let code = 302;
        let location = first;
        if (typeof first === 'number') {
            code = first;
            location = second;
        }
        res.statusCode = code;
        res.setHeader('Location', String(location || '/'));
        res.end();
        return res;
    };

    res.sendFile = function sendFile(filePath, optionsOrCallback, maybeCallback) {
        const callback = typeof optionsOrCallback === 'function' ? optionsOrCallback : maybeCallback;
        const resolved = path.resolve(String(filePath));
        fs.stat(resolved, (statErr, stat) => {
            if (statErr || !stat.isFile()) {
                if (callback) {
                    callback(statErr || new Error('File not found'));
                } else if (!res.headersSent) {
                    res.status(404).send('Not Found');
                }
                return;
            }
            if (!res.getHeader('Content-Type')) {
                const ext = path.extname(resolved).toLowerCase();
                res.setHeader('Content-Type', MIME_TYPES[ext] || 'application/octet-stream');
            }
            res.setHeader('Content-Length', String(stat.size));
            if ((req.method || 'GET').toUpperCase() === 'HEAD') {
                res.end();
                if (callback) callback();
                return;
            }
            const stream = fs.createReadStream(resolved);
            stream.on('error', (err) => {
                if (callback) {
                    callback(err);
                } else if (!res.headersSent) {
                    res.status(500).send('Internal Server Error');
                } else {
                    res.destroy(err);
                }
            });
            stream.on('end', () => {
                if (callback) callback();
            });
            stream.pipe(res);
        });
        return res;
    };
}

function resolvePluginEntryFile(pluginDir) {
    const pkgPath = path.join(pluginDir, 'package.json');
    if (fs.existsSync(pkgPath)) {
        try {
            const pkg = JSON.parse(fs.readFileSync(pkgPath, 'utf8'));
            if (typeof pkg.main === 'string' && pkg.main.trim()) {
                const candidate = path.resolve(pluginDir, pkg.main.trim());
                if (fs.existsSync(candidate) && fs.statSync(candidate).isFile()) {
                    return candidate;
                }
                for (const ext of ['.js', '.mjs', '.cjs']) {
                    if (fs.existsSync(candidate + ext) && fs.statSync(candidate + ext).isFile()) {
                        return candidate + ext;
                    }
                }
            }
        } catch (error) {
            throw new Error(`Invalid package.json: ${error.message}`);
        }
    }

    for (const filename of ['index.js', 'index.mjs', 'index.cjs']) {
        const candidate = path.join(pluginDir, filename);
        if (fs.existsSync(candidate) && fs.statSync(candidate).isFile()) {
            return candidate;
        }
    }

    return null;
}

function discoverPluginEntries(pluginsDir) {
    if (!fs.existsSync(pluginsDir)) {
        return [];
    }

    const entries = fs.readdirSync(pluginsDir, { withFileTypes: true })
        .sort((left, right) => left.name.localeCompare(right.name));
    const discovered = [];

    for (const entry of entries) {
        if (entry.name.startsWith('.') || entry.name === 'node_modules') {
            continue;
        }
        const fullPath = path.join(pluginsDir, entry.name);
        let stat;
        try {
            stat = fs.statSync(fullPath);
        } catch {
            continue;
        }

        if (stat.isDirectory()) {
            discovered.push({ folder: entry.name, dirPath: fullPath, entryFile: null });
        } else if (stat.isFile() && /\.(js|mjs|cjs)$/i.test(entry.name)) {
            discovered.push({ folder: entry.name, dirPath: null, entryFile: fullPath });
        }
    }

    return discovered;
}

function extractPluginExports(mod) {
    if (mod && typeof mod.init === 'function' && mod.info && typeof mod.info === 'object') {
        return { info: mod.info, init: mod.init, exit: mod.exit };
    }
    const def = mod?.default;
    if (def && typeof def.init === 'function' && def.info && typeof def.info === 'object') {
        return { info: def.info, init: def.init, exit: def.exit };
    }
    return null;
}

async function loadPlugins(pluginsDir) {
    const discovered = discoverPluginEntries(pluginsDir);
    const loaded = new Map();
    const errors = [];

    for (const item of discovered) {
        try {
            const entryFile = item.entryFile ?? resolvePluginEntryFile(item.dirPath);
            if (!entryFile) {
                continue;
            }
            const mod = await import(pathToFileURL(entryFile).href);
            const plugin = extractPluginExports(mod);
            if (!plugin) {
                errors.push({
                    folder: item.folder,
                    error: 'Plugin module must export { info: { id, name }, init(router) }',
                });
                continue;
            }

            const id = typeof plugin.info.id === 'string' ? plugin.info.id.trim() : '';
            if (!id || id.includes('/') || id.includes('\\') || id === '.' || id === '..') {
                errors.push({
                    folder: item.folder,
                    error: `Invalid plugin info.id: ${JSON.stringify(plugin.info.id)}`,
                });
                continue;
            }
            if (loaded.has(id)) {
                errors.push({
                    folder: item.folder,
                    error: `Duplicate plugin id: ${id}`,
                });
                continue;
            }

            const router = createRouter();
            await plugin.init(router);
            loaded.set(id, {
                id,
                name: typeof plugin.info.name === 'string' && plugin.info.name.trim()
                    ? plugin.info.name.trim()
                    : id,
                description: typeof plugin.info.description === 'string' && plugin.info.description.trim()
                    ? plugin.info.description.trim()
                    : undefined,
                folder: item.folder,
                router,
                exit: typeof plugin.exit === 'function' ? plugin.exit : null,
            });
        } catch (error) {
            const message = error instanceof Error ? error.message : String(error);
            process.stderr.write(`[server-plugin-host] Failed to load plugin "${item.folder}": ${message}\n`);
            errors.push({ folder: item.folder, error: message });
        }
    }

    return { loaded, errors };
}

function verifySecret(req, expectedSecret) {
    if (!expectedSecret) {
        return true;
    }
    const provided = req.headers[SECRET_HEADER];
    if (typeof provided !== 'string') {
        return false;
    }
    const left = Buffer.from(provided, 'utf8');
    const right = Buffer.from(expectedSecret, 'utf8');
    if (left.length !== right.length) {
        return false;
    }
    return crypto.timingSafeEqual(left, right);
}

function sendJsonError(res, statusCode, message) {
    if (res.writableEnded) return;
    if (!res.headersSent) {
        res.statusCode = statusCode;
        res.setHeader('Content-Type', 'application/json; charset=utf-8');
    }
    res.end(JSON.stringify({ error: message }));
}

async function run() {
    const options = parseArgs(process.argv.slice(2));
    if (options.managed) {
        redirectConsoleToStderr();
    }

    const userContext = {
        profile: {
            handle: 'default-user',
            name: 'User',
            admin: true,
            enabled: true,
        },
        directories: buildUserDirectories(options.userDir),
    };

    const { loaded, errors } = await loadPlugins(options.pluginsDir);
    const pluginSummaries = Array.from(loaded.values()).map((plugin) => ({
        id: plugin.id,
        name: plugin.name,
        ...(plugin.description ? { description: plugin.description } : {}),
        folder: plugin.folder,
    }));

    const server = http.createServer(async (req, res) => {
        if (!verifySecret(req, options.secret)) {
            sendJsonError(res, 403, 'Forbidden');
            return;
        }

        const originalUrl = req.url || '/';
        const queryIndex = originalUrl.indexOf('?');
        const rawPathname = queryIndex >= 0 ? originalUrl.slice(0, queryIndex) : originalUrl;
        const search = queryIndex >= 0 ? originalUrl.slice(queryIndex) : '';

        if (rawPathname === INTERNAL_STATUS_PATH && (req.method === 'GET' || req.method === 'HEAD')) {
            const payload = Buffer.from(JSON.stringify({
                ok: true,
                nodeVersion: process.version,
                pluginsDir: options.pluginsDir,
                plugins: pluginSummaries,
                errors,
            }), 'utf8');
            res.statusCode = 200;
            res.setHeader('Content-Type', 'application/json; charset=utf-8');
            res.setHeader('Content-Length', String(payload.byteLength));
            res.end(req.method === 'HEAD' ? undefined : payload);
            return;
        }

        if (!rawPathname.startsWith(PLUGINS_MOUNT_PREFIX)) {
            sendJsonError(res, 404, `Not Found: ${rawPathname}`);
            return;
        }

        const remainder = rawPathname.slice(PLUGINS_MOUNT_PREFIX.length);
        const slashIndex = remainder.indexOf('/');
        const rawPluginId = slashIndex >= 0 ? remainder.slice(0, slashIndex) : remainder;
        const pluginId = safeDecodeURIComponent(rawPluginId);
        const plugin = loaded.get(pluginId);

        if (!plugin) {
            sendJsonError(res, 404, `Server plugin not found: ${pluginId}`);
            return;
        }

        const baseUrl = `${PLUGINS_MOUNT_PREFIX}${rawPluginId}`;
        const relativePath = slashIndex >= 0 ? remainder.slice(slashIndex) : '/';

        decorateRequest(req, {
            originalUrl,
            baseUrl,
            relativePath,
            search,
            user: userContext,
        });
        decorateResponse(req, res);

        try {
            await parseRequestBody(req);
        } catch (error) {
            sendJsonError(res, error?.statusCode || 400, error instanceof Error ? error.message : String(error));
            return;
        }

        plugin.router.handle(req, res, (err) => {
            if (res.writableEnded) {
                return;
            }
            if (err) {
                const status = Number.isInteger(err.statusCode)
                    ? err.statusCode
                    : Number.isInteger(err.status)
                        ? err.status
                        : 500;
                const message = err instanceof Error ? err.message : String(err);
                process.stderr.write(`[server-plugin-host] Unhandled plugin error (${pluginId}): ${message}\n`);
                sendJsonError(res, status, message);
                return;
            }
            sendJsonError(res, 404, `Plugin route not found: ${req.method} ${originalUrl}`);
        });
    });

    await new Promise((resolve, reject) => {
        server.once('error', reject);
        server.listen(options.port, options.host, () => {
            server.removeListener('error', reject);
            resolve();
        });
    });

    const address = server.address();
    const listeningPort = typeof address === 'object' && address ? address.port : options.port;
    const listeningHost = typeof address === 'object' && address ? address.address : options.host;

    let shuttingDown = false;
    async function shutdown(exitCode = 0) {
        if (shuttingDown) return;
        shuttingDown = true;

        await new Promise((resolve) => {
            server.close(() => resolve());
            if (typeof server.closeAllConnections === 'function') {
                server.closeAllConnections();
            }
        });

        for (const plugin of loaded.values()) {
            if (!plugin.exit) continue;
            try {
                await Promise.race([
                    Promise.resolve(plugin.exit()),
                    new Promise((resolve) => setTimeout(resolve, EXIT_HOOK_TIMEOUT_MS)),
                ]);
            } catch (error) {
                process.stderr.write(`[server-plugin-host] Plugin "${plugin.id}" exit() error: ${error}\n`);
            }
        }

        process.exit(exitCode);
    }

    process.on('SIGTERM', () => { void shutdown(0); });
    process.on('SIGINT', () => { void shutdown(0); });

    if (options.watchStdin) {
        process.stdin.resume();
        process.stdin.on('end', () => { void shutdown(0); });
        process.stdin.on('close', () => { void shutdown(0); });
    }

    const readyPayload = {
        ready: true,
        host: listeningHost,
        port: listeningPort,
        nodeVersion: process.version,
        pluginsDir: options.pluginsDir,
        plugins: pluginSummaries,
        errors,
    };

    if (options.managed) {
        process.stdout.write(`${READY_PREFIX}${JSON.stringify(readyPayload)}\n`);
    } else {
        process.stdout.write(
            `TauriTavern server plugin host listening on http://${listeningHost}:${listeningPort} (${pluginSummaries.length} plugin(s) loaded from ${options.pluginsDir})\n`,
        );
    }
}

run().catch((error) => {
    const message = error instanceof Error ? error.stack || error.message : String(error);
    process.stderr.write(`[server-plugin-host] Fatal startup error: ${message}\n`);
    process.exit(1);
});
