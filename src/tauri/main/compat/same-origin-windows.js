export const SAME_ORIGIN_WINDOW_ATTACH_KEY = '__TAURITAVERN_ATTACH_SAME_ORIGIN_WINDOW__';

function getHostOrigin() {
    const origin = String(window.origin || window.location?.origin || '');
    return origin && origin !== 'null' ? origin : String(window.location?.origin || '');
}

export function getWindowOrigin(targetWindow) {
    try {
        const origin = String(targetWindow?.origin || '');
        if (origin && origin !== 'null') {
            return origin;
        }

        const locationOrigin = String(targetWindow?.location?.origin || '');
        if (locationOrigin && locationOrigin !== 'null') {
            return locationOrigin;
        }

        return getHostOrigin();
    } catch {
        return getHostOrigin();
    }
}

function isAccessibleSameOriginWindow(targetWindow) {
    if (!targetWindow) {
        return false;
    }

    if (targetWindow === window) {
        return true;
    }

    try {
        if (targetWindow.closed) {
            return false;
        }

        // Accessing `document` enforces same-origin script access (throws for
        // cross-origin windows and sandboxed iframes without allow-same-origin).
        void targetWindow.document;

        const targetOrigin = String(targetWindow.origin || targetWindow.location?.origin || '');
        const hostOrigin = getHostOrigin();
        return Boolean(hostOrigin && hostOrigin !== 'null' && targetOrigin === hostOrigin);
    } catch {
        return false;
    }
}

export function installSameOriginWindowPatches(interceptors, downloadBridge, { runtimeCompat } = {}) {
    const trackedIframes = new WeakSet();
    const observedDocuments = new WeakSet();
    const lifecycleDocuments = new WeakSet();

    const patchWindow = (targetWindow) => {
        if (!isAccessibleSameOriginWindow(targetWindow)) {
            return;
        }

        runtimeCompat?.(targetWindow);
        interceptors.patchFetch(targetWindow);
        interceptors.patchJQueryAjax(targetWindow);
        downloadBridge.patchWindow(targetWindow);

        let targetDocument = null;
        try {
            targetDocument = targetWindow.document;
        } catch {
            return;
        }

        if (!targetDocument) {
            return;
        }

        watchDocumentIframes(targetWindow, targetDocument);

        if (targetWindow !== window && !lifecycleDocuments.has(targetDocument)) {
            lifecycleDocuments.add(targetDocument);
            const repatch = () => patchWindow(targetWindow);
            if (targetDocument.readyState === 'loading') {
                targetDocument.addEventListener('DOMContentLoaded', repatch, { once: true });
            }
            targetWindow.addEventListener('load', repatch, { once: true });
        }
    };

    const watchIframe = (iframeElement) => {
        if (!iframeElement || trackedIframes.has(iframeElement)) {
            return;
        }

        trackedIframes.add(iframeElement);

        const patchFromIframe = () => {
            try {
                patchWindow(iframeElement.contentWindow);
            } catch {
                // Ignore cross-origin access failures.
            }
        };

        iframeElement.addEventListener('load', patchFromIframe);
        patchFromIframe();
    };

    const scanForIframes = (targetWindow, rootNode) => {
        const ElementCtor = targetWindow.Element;
        const IFrameCtor = targetWindow.HTMLIFrameElement;
        if (!ElementCtor || !(rootNode instanceof ElementCtor)) {
            return;
        }

        if (IFrameCtor && rootNode instanceof IFrameCtor) {
            watchIframe(rootNode);
        }

        for (const iframeElement of rootNode.querySelectorAll('iframe')) {
            watchIframe(iframeElement);
        }
    };

    const watchDocumentIframes = (targetWindow, targetDocument) => {
        const root = targetDocument.documentElement;
        if (!root || observedDocuments.has(targetDocument)) {
            return;
        }

        observedDocuments.add(targetDocument);
        scanForIframes(targetWindow, root);

        const ObserverCtor = targetWindow.MutationObserver || MutationObserver;
        const observer = new ObserverCtor((records) => {
            for (const record of records) {
                for (const addedNode of record.addedNodes) {
                    scanForIframes(targetWindow, addedNode);
                }
            }
        });
        observer.observe(root, { childList: true, subtree: true });
        targetWindow.addEventListener('beforeunload', () => observer.disconnect(), { once: true });
    };

    Object.defineProperty(window, SAME_ORIGIN_WINDOW_ATTACH_KEY, {
        value: patchWindow,
        configurable: true,
        writable: true,
    });

    watchDocumentIframes(window, document);

    if (typeof window.open === 'function') {
        const originalOpen = window.open.bind(window);
        window.open = function patchedWindowOpen(...args) {
            const openedWindow = originalOpen(...args);
            if (!openedWindow) {
                return openedWindow;
            }

            // Native child windows attach synchronously at document start via
            // SAME_ORIGIN_WINDOW_ATTACH_KEY; patch immediately for synchronous
            // about:blank / non-Tauri browser environments as well.
            patchWindow(openedWindow);
            return openedWindow;
        };
    }

    return {
        patchWindow,
    };
}
