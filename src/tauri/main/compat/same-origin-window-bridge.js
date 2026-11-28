// Installed at document start on all frames so same-origin iframes and child
// windows receive host fetch, download, and runtime bridges before any script runs.
(() => {
    const ATTACH_KEY = '__TAURITAVERN_ATTACH_SAME_ORIGIN_WINDOW__';

    function findAttachHook() {
        let current = window;
        const seen = new Set();

        while (current && !seen.has(current)) {
            seen.add(current);
            let parent = null;
            let opener = null;
            try {
                if (current.parent && current.parent !== current) {
                    parent = current.parent;
                }
            } catch {
                parent = null;
            }
            try {
                if (current.opener && !current.opener.closed) {
                    opener = current.opener;
                }
            } catch {
                opener = null;
            }

            const next = parent || opener;
            if (!next) {
                return null;
            }

            try {
                const attach = next[ATTACH_KEY];
                if (typeof attach === 'function') {
                    return attach;
                }
            } catch {
                // Cross-origin or sandboxed frames/windows cannot access host hooks.
                return null;
            }

            current = next;
        }

        return null;
    }

    const attach = findAttachHook();
    if (!attach) {
        return;
    }

    try {
        attach(window);
    } catch (error) {
        console.error('TauriTavern: Failed to attach same-origin window bridge:', error);
    }
})();
