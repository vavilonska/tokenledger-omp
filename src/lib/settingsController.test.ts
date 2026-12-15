import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { AppSettings, SettingsViewState } from './types';
import { SettingsController } from './settingsController.svelte';

const mocks = vi.hoisted(() => ({
  getAppSettings: vi.fn(),
  saveAppSettings: vi.fn(),
}));

vi.mock('./backend', () => mocks);

function settingsView(
  theme: AppSettings['theme'] = 'system',
  settingsRevision = 0,
  accountRevision = 0,
): SettingsViewState {
  return {
    systemLanguage: 'en',
    settingsRevision,
    accountRevision,
    renamableProviderIds: [],
    notificationPermission: 'prompt',
    integrationError: null,
    trayAvailable: true,
    platformSummary: null,
    settings: {
      schemaVersion: 8,
      providerNames: {},
      providers: [],
      knownProviderIds: [],
      showTotalSpend: true,
      theme,
      density: 'default',
      language: 'system',
      reduceAnimations: false,
      windowMode: 'popup',
      menuBarStyle: 'text',
      usageDisplay: 'left',
      costDisplay: 'apiUsd',
      resetDisplay: 'countdown',
      timeFormat: 'system',
      alwaysShowPacing: false,
      launchAtLogin: false,
      autoCheckUpdates: true,
      dismissedUpdateVersion: null,
      lastUpdateCheckAt: null,
      globalShortcut: null,
      logLevel: 'info',
      notifications: { almostOut: false, cuttingItClose: false, willRunOut: false },
      totalSpendMetric: 'cost',
      totalSpendPeriod: 'today',
      detectionNoticeDismissed: false,
    },
  };
}

describe('SettingsController', () => {
  beforeEach(() => {
    mocks.getAppSettings.mockReset();
    mocks.saveAppSettings.mockReset();
  });

  it('serializes saves and keeps the latest optimistic revision', async () => {
    const resolvers: Array<(state: SettingsViewState) => void> = [];
    mocks.saveAppSettings.mockImplementation(
      (settings: AppSettings, expectedSettingsRevision: number) =>
        new Promise<SettingsViewState>((resolve) => {
          resolvers.push(() =>
            resolve({ ...settingsView('system', expectedSettingsRevision + 1), settings }),
          );
        }),
    );
    const controller = new SettingsController(vi.fn());
    controller.setState(settingsView());

    const firstSave = controller.save({ ...settingsView().settings, theme: 'light' });
    const secondSave = controller.save({ ...settingsView().settings, theme: 'dark' });

    expect(controller.state?.settings.theme).toBe('dark');
    await vi.waitFor(() => expect(mocks.saveAppSettings).toHaveBeenCalledTimes(1));
    expect(mocks.saveAppSettings).toHaveBeenCalledWith(expect.any(Object), 0, 0, false);
    resolvers[0](settingsView('light', 1));
    await vi.waitFor(() => expect(mocks.saveAppSettings).toHaveBeenCalledTimes(2));
    expect(mocks.saveAppSettings).toHaveBeenLastCalledWith(expect.any(Object), 1, 0, false);
    resolvers[1](settingsView('dark', 2));
    await Promise.all([firstSave, secondSave]);
    expect(controller.state?.settings.theme).toBe('dark');
    expect(controller.state?.settingsRevision).toBe(2);
  });

  it('captures toggle intent when queued but takes both revisions from the last response', async () => {
    const controller = new SettingsController(vi.fn());
    const initial = settingsView('system', 3, 5);
    controller.setState(initial);
    // The system entry disappeared again before the first save returned.
    mocks.saveAppSettings
      .mockResolvedValueOnce(settingsView('system', 4, 6))
      .mockResolvedValueOnce(settingsView('dark', 5, 7))
      .mockResolvedValueOnce(settingsView('dark', 6, 7));

    const enable = controller.save({ ...initial.settings, launchAtLogin: true });
    const theme = controller.save({ ...controller.state!.settings, theme: 'dark' });
    const disable = controller.save({ ...controller.state!.settings, launchAtLogin: false });
    await Promise.all([enable, theme, disable]);

    expect(mocks.saveAppSettings.mock.calls).toEqual([
      [expect.objectContaining({ launchAtLogin: true }), 3, 5, true],
      [expect.objectContaining({ theme: 'dark', launchAtLogin: true }), 4, 6, false],
      [expect.objectContaining({ launchAtLogin: false }), 5, 7, true],
    ]);
    expect(controller.state).toEqual(settingsView('dark', 6, 7));
  });

  it('reloads persisted state after the latest save fails', async () => {
    const onError = vi.fn();
    mocks.saveAppSettings.mockRejectedValue('Autostart unavailable.');
    mocks.getAppSettings.mockResolvedValue(settingsView('system'));
    const controller = new SettingsController(onError);
    controller.setState(settingsView('light'));

    controller.save({ ...settingsView().settings, theme: 'dark' });

    await vi.waitFor(() => expect(controller.state?.settings.theme).toBe('system'));
    expect(onError).toHaveBeenCalledWith('Autostart unavailable.');
  });

  it('reloads an external account change after pending saves settle', async () => {
    let finishSave: ((state: SettingsViewState) => void) | undefined;
    mocks.saveAppSettings.mockImplementation(
      () => new Promise<SettingsViewState>((resolve) => (finishSave = resolve)),
    );
    const external = {
      ...settingsView('dark', 2, 1),
    };
    mocks.getAppSettings.mockResolvedValue(external);
    const controller = new SettingsController(vi.fn());
    controller.setState(settingsView());

    controller.save({ ...settingsView().settings, theme: 'light' });
    await vi.waitFor(() => expect(mocks.saveAppSettings).toHaveBeenCalledTimes(1));
    controller.acceptExternalState(external);
    expect(controller.state?.accountRevision).toBe(0);
    finishSave?.(settingsView('light', 1));

    await vi.waitFor(() => expect(mocks.getAppSettings).toHaveBeenCalledTimes(1));
    await vi.waitFor(() => expect(controller.state?.accountRevision).toBe(1));
    expect(controller.state?.settings.theme).toBe('dark');
  });

  it('applies the newest queued event even when the follow-up refresh fails', async () => {
    let finishSave: ((state: SettingsViewState) => void) | undefined;
    mocks.saveAppSettings.mockImplementation(
      () => new Promise<SettingsViewState>((resolve) => (finishSave = resolve)),
    );
    mocks.getAppSettings.mockRejectedValue(new Error('offline'));
    const controller = new SettingsController(vi.fn());
    controller.setState(settingsView());

    const save = controller.save(settingsView('light').settings);
    await vi.waitFor(() => expect(mocks.saveAppSettings).toHaveBeenCalledTimes(1));
    controller.acceptExternalState(settingsView('dark', 2, 1));
    finishSave?.(settingsView('light', 1));

    await save;
    await vi.waitFor(() => expect(controller.state?.settingsRevision).toBe(2));
    expect(controller.state?.accountRevision).toBe(1);
    expect(controller.state?.settings.theme).toBe('dark');
    await vi.waitFor(() => expect(mocks.getAppSettings).toHaveBeenCalledTimes(1));
  });

  it('does not replace a mutation response with an equal-revision queued event', async () => {
    let finishSave: ((state: SettingsViewState) => void) | undefined;
    mocks.saveAppSettings.mockImplementation(
      () => new Promise<SettingsViewState>((resolve) => (finishSave = resolve)),
    );
    mocks.getAppSettings.mockRejectedValue(new Error('offline'));
    const controller = new SettingsController(vi.fn());
    controller.setState(settingsView());

    const save = controller.save(settingsView('light').settings);
    await vi.waitFor(() => expect(mocks.saveAppSettings).toHaveBeenCalledTimes(1));
    controller.acceptExternalState(settingsView('dark', 1));
    finishSave?.(settingsView('light', 1));

    await save;
    expect(controller.state?.settings.theme).toBe('light');
    expect(controller.state?.settingsRevision).toBe(1);
  });

  it('never replaces a newer account state with an older response', () => {
    const controller = new SettingsController(vi.fn());
    controller.setState(settingsView('dark', 2, 2));

    controller.setState(settingsView('light', 1, 1));
    controller.acceptExternalState(settingsView('light', 3, 1));

    expect(controller.state?.accountRevision).toBe(2);
    expect(controller.state?.settingsRevision).toBe(2);
    expect(controller.state?.settings.theme).toBe('dark');
  });

  it('preserves a local draft until its queued external state can be reconciled', async () => {
    let finishSave: ((state: SettingsViewState) => void) | undefined;
    mocks.saveAppSettings.mockImplementation(
      () => new Promise<SettingsViewState>((resolve) => (finishSave = resolve)),
    );
    mocks.getAppSettings.mockRejectedValue(new Error('offline'));
    const controller = new SettingsController(vi.fn());
    controller.setState(settingsView());
    controller.beginDraft();
    controller.setDraftSettings(settingsView('light').settings);

    controller.acceptExternalState(settingsView('dark', 1));
    await controller.refreshIfIdle();
    expect(controller.state?.settings.theme).toBe('light');
    expect(mocks.getAppSettings).not.toHaveBeenCalled();

    const save = controller.save(controller.state!.settings);
    controller.endDraft();
    await vi.waitFor(() => expect(mocks.saveAppSettings).toHaveBeenCalledTimes(1));
    finishSave?.(settingsView('light', 1));
    await save;

    expect(controller.state?.settings.theme).toBe('light');
    expect(controller.state?.settingsRevision).toBe(1);
  });

  it('uses the same queue and revisions for non-save mutations', async () => {
    let finishSave: ((state: SettingsViewState) => void) | undefined;
    mocks.saveAppSettings.mockImplementation(
      () => new Promise<SettingsViewState>((resolve) => (finishSave = resolve)),
    );
    const mutation = vi.fn().mockResolvedValue(settingsView('system', 2));
    const controller = new SettingsController(vi.fn());
    controller.setState(settingsView());

    const save = controller.save(settingsView('light').settings);
    const reset = controller.runMutation(mutation);

    await vi.waitFor(() => expect(mocks.saveAppSettings).toHaveBeenCalledTimes(1));
    expect(mutation).not.toHaveBeenCalled();
    finishSave?.(settingsView('light', 1));
    await vi.waitFor(() => expect(mutation).toHaveBeenCalledWith(1, 0));
    await Promise.all([save, reset]);
    expect(controller.state?.settingsRevision).toBe(2);
  });

  it('cancels queued snapshot mutations and reloads after a failure', async () => {
    const onError = vi.fn();
    mocks.saveAppSettings.mockRejectedValue('Settings changed.');
    mocks.getAppSettings.mockResolvedValue(settingsView('dark', 1));
    const mutation = vi.fn().mockResolvedValue(settingsView('system', 2));
    const controller = new SettingsController(onError);
    controller.setState(settingsView());

    const save = controller.save({ ...settingsView('light').settings, launchAtLogin: true });
    const reset = controller.runMutation(mutation);

    await expect(reset).rejects.toThrow('Settings changed before this operation could start.');
    await save;
    expect(mutation).not.toHaveBeenCalled();
    expect(mocks.getAppSettings).toHaveBeenCalledTimes(1);
    expect(controller.state?.settings.theme).toBe('dark');
    expect(controller.state?.settings.launchAtLogin).toBe(false);
    expect(onError).toHaveBeenCalledWith('Settings changed.');
  });
});
