import { useLayoutEffect, useRef, useState } from 'react';

import type {
    ServerPluginHostMode,
    ServerPluginStatus,
    SettingsActions,
    SettingsCapabilities,
    SettingsDraft,
    SettingsTranslate,
} from './SettingsContract';
import { ActionButton, SelectField, SettingRow, ToggleSwitch } from './SettingsComponents';
import { serverPluginsStatusText, serverPluginsSummary, translateOptions } from './SettingsText';

type ServerPluginsDraft = SettingsDraft['serverPlugins'];

const HOST_MODE_OPTIONS = [
    { value: 'local', labelKey: 'Local (Node.js)' },
    { value: 'remote', labelKey: 'Remote Host' },
];

type SettingsServerPluginsSectionProps = {
    capabilities: SettingsCapabilities;
    serverPlugins: ServerPluginsDraft;
    status: ServerPluginStatus | null;
    reloadServerPlugins: SettingsActions['reloadServerPlugins'];
    tr: SettingsTranslate;
    onPatch: (patch: Partial<ServerPluginsDraft>) => void;
    onStatusChange: (status: ServerPluginStatus | null) => void;
};

export function SettingsServerPluginsSection({
    capabilities,
    serverPlugins,
    status,
    reloadServerPlugins,
    tr,
    onPatch,
    onStatusChange,
}: SettingsServerPluginsSectionProps) {
    const [open, setOpen] = useState(() => serverPlugins.enabled);
    const [reloading, setReloading] = useState(false);
    const [focusTick, setFocusTick] = useState(0);
    const remoteUrlRef = useRef<HTMLInputElement>(null);

    const effectiveMode: ServerPluginHostMode = capabilities.supportsLocalServerPlugins
        ? serverPlugins.mode
        : 'remote';

    useLayoutEffect(() => {
        if (focusTick === 0 || effectiveMode !== 'remote') {
            return;
        }
        remoteUrlRef.current?.focus();
    }, [focusTick, effectiveMode]);

    function handleEnabledChange(enabled: boolean): void {
        const patch: Partial<ServerPluginsDraft> = { enabled };
        if (enabled && !capabilities.supportsLocalServerPlugins && serverPlugins.mode !== 'remote') {
            patch.mode = 'remote';
        }
        onPatch(patch);
        if (!enabled) {
            return;
        }
        setOpen(true);
        setFocusTick(tick => tick + 1);
    }

    function handleModeChange(value: string): void {
        const mode: ServerPluginHostMode = value === 'remote' ? 'remote' : 'local';
        onPatch({ mode });
        if (mode === 'remote') {
            setFocusTick(tick => tick + 1);
        }
    }

    async function handleReload(): Promise<void> {
        setReloading(true);
        try {
            const nextStatus = await reloadServerPlugins();
            if (nextStatus) {
                onStatusChange(nextStatus);
            }
        } finally {
            setReloading(false);
        }
    }

    const statusText = serverPluginsStatusText(status, tr);
    const hasLoadErrors = Boolean(status?.loadErrors?.length);

    return (
        <details
            className="tt-settings-disclosure"
            open={open}
            onToggle={event => setOpen(event.currentTarget.open)}
        >
            <summary>
                <span>{tr('Server Plugins')}</span>
                <span className="tt-settings-summary-meta">
                    <small>{serverPluginsSummary(serverPlugins, effectiveMode, status, tr)}</small>
                    <i className="fa-solid fa-chevron-down" aria-hidden="true"></i>
                </span>
            </summary>
            <div className="tt-settings-disclosure-body">
                <SettingRow label={tr('Enable Server Plugins')}>
                    <ToggleSwitch
                        checked={serverPlugins.enabled}
                        ariaLabel={tr('Enable Server Plugins')}
                        onChange={handleEnabledChange}
                    />
                </SettingRow>

                {capabilities.supportsLocalServerPlugins && (
                    <SettingRow label={tr('Server Plugin Host Mode')}>
                        <SelectField
                            value={effectiveMode}
                            options={translateOptions(HOST_MODE_OPTIONS, tr)}
                            disabled={!serverPlugins.enabled}
                            ariaLabel={tr('Server Plugin Host Mode')}
                            onChange={handleModeChange}
                        />
                    </SettingRow>
                )}

                {effectiveMode === 'local' && capabilities.supportsLocalServerPlugins && (
                    <>
                        {status?.pluginsDir && (
                            <SettingRow label={tr('Plugins Folder')}>
                                <input
                                    className="text_pole tt-settings-input"
                                    type="text"
                                    readOnly
                                    value={status.pluginsDir}
                                    aria-label={tr('Plugins Folder')}
                                />
                            </SettingRow>
                        )}
                        <SettingRow label={tr('Node.js Executable (Optional)')}>
                            <input
                                className="text_pole tt-settings-input"
                                type="text"
                                value={serverPlugins.nodePath}
                                disabled={!serverPlugins.enabled}
                                placeholder="node"
                                aria-label={tr('Node.js Executable (Optional)')}
                                onChange={event => onPatch({ nodePath: event.target.value })}
                            />
                        </SettingRow>
                        <small className="tt-settings-section-note">
                            {tr('Runs SillyTavern server plugins (/api/plugins/*) via local Node.js (>= 20). Place plugins in the plugins folder and click Reload after changes.')}
                        </small>
                    </>
                )}

                {effectiveMode === 'remote' && (
                    <>
                        <SettingRow label={tr('Server Plugin Host URL')}>
                            <input
                                ref={remoteUrlRef}
                                className="text_pole tt-settings-input"
                                type="text"
                                value={serverPlugins.remoteUrl}
                                disabled={!serverPlugins.enabled}
                                placeholder="http://127.0.0.1:8123"
                                aria-label={tr('Server Plugin Host URL')}
                                onChange={event => onPatch({ remoteUrl: event.target.value })}
                            />
                        </SettingRow>
                        <small className="tt-settings-section-note">
                            {capabilities.supportsLocalServerPlugins
                                ? tr('Forwards /api/plugins/* to an external TauriTavern server-plugin-host or SillyTavern server.')
                                : tr('Local Node.js execution requires Desktop. On mobile, connect to a Termux or LAN plugin host running server-plugin-host.mjs or SillyTavern.')}
                        </small>
                    </>
                )}

                {status?.enabled && (
                    <SettingRow label={tr('Plugin Host Status')}>
                        <ActionButton
                            label={tr('Reload Plugins')}
                            icon="fa-arrows-rotate"
                            disabled={reloading}
                            onClick={() => void handleReload()}
                        />
                    </SettingRow>
                )}

                {statusText && (
                    <small className={status?.state === 'error' ? 'tt-settings-warning' : 'tt-settings-status'}>
                        {statusText}
                    </small>
                )}

                {hasLoadErrors && status && (
                    <small className="tt-settings-warning">
                        {status.loadErrors.map(item => `${item.folder}: ${item.error}`).join('\n')}
                    </small>
                )}
            </div>
        </details>
    );
}
