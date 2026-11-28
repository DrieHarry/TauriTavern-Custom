import { openExternalUrl } from '../../../../tauri-bridge.js';

const COMPAT_KEY = '__TAURITAVERN_MOBILE_WINDOW_OPEN_COMPAT__';
const EXTERNAL_PROTOCOLS = new Set(['http:', 'https:', 'mailto:', 'tel:']);

function isUrlLike(value) {
    return Object.prototype.toString.call(value) === '[object URL]' && typeof value?.href === 'string';
}

function resolveExternalTarget(targetWindow, target) {
    const value = String(isUrlLike(target) ? target.href : target ?? '').trim();
    if (!value) {
        return null;
    }

    try {
        const baseHref = targetWindow.location?.href && targetWindow.location.href !== 'about:blank'
            ? targetWindow.location.href
            : window.location.href;
        const url = new URL(value, baseHref);
        if (!EXTERNAL_PROTOCOLS.has(url.protocol)) {
            return null;
        }

        const currentOrigin = targetWindow.origin && targetWindow.origin !== 'null'
            ? targetWindow.origin
            : window.location.origin;
        if ((url.protocol === 'http:' || url.protocol === 'https:')
            && url.origin === currentOrigin) {
            return null;
        }

        return url;
    } catch {
        return null;
    }
}

export function installMobileWindowOpenCompat(targetWindow = window) {
    if (!targetWindow) {
        return;
    }

    try {
        if (targetWindow[COMPAT_KEY]) {
            return;
        }
        targetWindow[COMPAT_KEY] = true;
    } catch {
        return;
    }

    if (typeof targetWindow.open !== 'function') {
        return;
    }

    const originalOpen = targetWindow.open.bind(targetWindow);
    targetWindow.open = function mobileWindowOpen(url, target, features, ...rest) {
        const externalTarget = resolveExternalTarget(targetWindow, url);
        if (externalTarget) {
            void openExternalUrl(externalTarget).catch((error) => {
                console.error('Failed to open external URL:', error);
            });
            return null;
        }

        return originalOpen(url, target, features, ...rest);
    };
}
