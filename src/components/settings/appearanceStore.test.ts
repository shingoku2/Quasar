import { describe, it, expect, beforeEach } from 'vitest';
import {
  defaultSettings,
  applyAppearance,
  applyStoredAppearance,
  loadStoredSettings,
  saveStoredSettings,
} from './appearanceStore';

describe('appearanceStore', () => {
  beforeEach(() => {
    localStorage.clear();
    document.documentElement.removeAttribute('data-theme');
    document.documentElement.style.cssText = '';
  });

  it('returns defaultSettings when storage is empty', () => {
    expect(loadStoredSettings()).toEqual(defaultSettings);
  });

  it('persists and loads saved settings', () => {
    const custom = { appearance: { theme: 'light' as const, accentColor: '#ff0000' } };
    saveStoredSettings(custom);
    expect(loadStoredSettings()).toEqual(custom);
  });

  it('falls back to defaultSettings on corrupt JSON', () => {
    localStorage.setItem('quasar_settings', '{not-json');
    expect(loadStoredSettings()).toEqual(defaultSettings);
  });

  it('merges partial saved settings with defaults', () => {
    localStorage.setItem('quasar_settings', JSON.stringify({ appearance: { theme: 'light' } }));
    expect(loadStoredSettings()).toEqual({
      appearance: { theme: 'light', accentColor: defaultSettings.appearance.accentColor },
    });
  });

  it('applies theme attribute and accent CSS variable to documentElement', () => {
    applyAppearance('light', '#123456');
    expect(document.documentElement.getAttribute('data-theme')).toBe('light');
    expect(document.documentElement.style.getPropertyValue('--color-accent')).toBe('#123456');

    applyAppearance('dark', '#654321');
    expect(document.documentElement.getAttribute('data-theme')).toBe('dark');
    expect(document.documentElement.style.getPropertyValue('--color-accent')).toBe('#654321');
  });

  it('applyStoredAppearance loads from storage and applies it', () => {
    saveStoredSettings({ appearance: { theme: 'light', accentColor: '#00ff88' } });
    applyStoredAppearance();
    expect(document.documentElement.getAttribute('data-theme')).toBe('light');
    expect(document.documentElement.style.getPropertyValue('--color-accent')).toBe('#00ff88');
  });
});
