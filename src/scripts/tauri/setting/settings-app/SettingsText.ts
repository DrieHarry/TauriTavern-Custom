/**
 * Pure display-text builders for the Settings view. No state, no React, no
 * host access — the React components consume these as plain functions.
 */

import { formatBytes } from '../format-bytes.js';
import type {
    ChatBackupStorageStats,
    DynamicThemeDraft,
    ServerPluginHostMode,
    ServerPluginStatus,
    SettingsDataRootState,
    SettingsOption,
    SettingsTranslate,
} from './SettingsContract';

export function translateOptions(
    options: { value: string; labelKey: string }[],
    tr: SettingsTranslate,
): SettingsOption[] {
    return options.map(option => ({ value: option.value, label: tr(option.labelKey) }));
}

export type ZstdCompressionHint = { summary: string; before: string; saved: string; after: string };

export function zstdCompressionHint(
    tr: SettingsTranslate,
    enabled: boolean,
    stats: ChatBackupStorageStats | null,
): ZstdCompressionHint {
    const summary = tr('Saves substantial space, but SillyTavern cannot read this format.');
    const originalBytes = stats?.originalBytes ?? 0;
    const storedBytes = stats?.storedBytes ?? 0;
    if (!enabled || originalBytes <= storedBytes) {
        return { summary, before: '', saved: '', after: '' };
    }

    const ratio = Math.round(storedBytes / originalBytes * 100);
    const [before = '', after = ''] = tr(
        'Compressed backups currently use about {ratio}% of their original size and have saved about {saved}.',
    )
        .replace('{ratio}', String(ratio))
        .split('{saved}');
    return { summary, before, saved: formatBytes(originalBytes - storedBytes), after };
}

export function dataRootSummary(dataRoot: SettingsDataRootState | null, tr: SettingsTranslate): string {
    if (!dataRoot) {
        return '';
    }
    if (dataRoot.migrationError) {
        return tr('Data directory migration failed:');
    }
    if (dataRoot.migrationPending) {
        return tr('Data directory migration is pending.');
    }
    return dataRoot.currentDataRoot;
}

/** Disclosure meta shows live state instead of a "click to expand" hint. */
export function requestProxySummary(
    proxy: { enabled: boolean; url: string },
    tr: SettingsTranslate,
): string {
    if (!proxy.enabled) {
        return tr('Off');
    }
    return proxy.url || tr('Enabled');
}

export function serverPluginsSummary(
    serverPlugins: { enabled: boolean; remoteUrl: string },
    effectiveMode: ServerPluginHostMode,
    status: ServerPluginStatus | null,
    tr: SettingsTranslate,
): string {
    if (!serverPlugins.enabled) {
        return tr('Off');
    }
    if (status?.state === 'error') {
        return tr('Error');
    }
    if (effectiveMode === 'remote') {
        return serverPlugins.remoteUrl.trim() || tr('Remote Host');
    }
    if (status?.state === 'running') {
        const count = status.plugins.length;
        return count === 1
            ? `${tr('Running')} (1)`
            : `${tr('Running')} (${count})`;
    }
    return tr('Local (Node.js)');
}

export function serverPluginsStatusText(
    status: ServerPluginStatus | null,
    tr: SettingsTranslate,
): string {
    if (!status || !status.enabled) {
        return '';
    }
    if (status.state === 'error' && status.error) {
        return status.error;
    }
    const parts: string[] = [];
    if (status.state === 'running') {
        parts.push(status.nodeVersion ? `${tr('Running')} (${status.nodeVersion})` : tr('Running'));
    } else if (status.state === 'remote_ready') {
        parts.push(status.endpoint ? `${tr('Connected')}: ${status.endpoint}` : tr('Connected'));
    } else if (status.state === 'starting') {
        parts.push(tr('Starting...'));
    }
    if (status.plugins.length > 0) {
        parts.push(`${tr('Loaded')}: ${status.plugins.map(plugin => plugin.id).join(', ')}`);
    } else if (status.state === 'running') {
        parts.push(tr('No server plugins found in plugins folder.'));
    }
    return parts.join(' · ');
}

export function dynamicAppearanceSummary(theme: DynamicThemeDraft, tr: SettingsTranslate): string {
    const themeSummary = theme.themeEnabled
        ? [theme.dayTheme, theme.nightTheme].filter(Boolean).join(' / ') || tr('Enabled')
        : tr('Off');
    return `${themeSummary} · ${tr(theme.wallpaperEnabled ? 'Enabled' : 'Off')}`;
}

export function dataRootStatus(dataRoot: SettingsDataRootState | null, tr: SettingsTranslate): string {
    if (!dataRoot) {
        return '';
    }
    if (dataRoot.migrationError) {
        return `${tr('Data directory migration failed:')} ${dataRoot.migrationError}`;
    }
    if (dataRoot.migrationPending) {
        const configuredLine = dataRoot.configuredDataRoot
            ? `${tr('Configured data directory:')} ${dataRoot.configuredDataRoot}`
            : '';
        const pendingLine = tr('Data directory migration is pending.');
        return configuredLine ? `${configuredLine}\n${pendingLine}` : pendingLine;
    }
    if (dataRoot.configuredDataRoot && dataRoot.configuredDataRoot !== dataRoot.currentDataRoot) {
        return `${tr('Configured data directory:')} ${dataRoot.configuredDataRoot}`;
    }
    return '';
}
