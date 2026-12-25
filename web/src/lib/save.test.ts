import { describe, expect, it } from 'vitest';
import { loadUnsaved, saveSettings, unsavedText } from './save';

const answer = (status: number, body: unknown) => async () => new Response(JSON.stringify(body), { status });

describe('save', () => {
  it('reads what differs from the config file and names it', async () => {
    const u = await loadUnsaved(answer(200, { unsaved: [{ key: 'video.fps_limit' }, { key: 'hid.pointer' }], read_only: false }));
    expect(unsavedText(u!)).toBe('Unsaved: frame rate limit, pointer.');
    expect(await loadUnsaved(answer(401, {}))).toBeNull();
    const d = await loadUnsaved(answer(200, { unsaved: [{ key: 'hid.otg.digitizer' }], read_only: false }));
    expect(unsavedText(d!)).toBe('Unsaved: pen & touch.');
  });
  it('throws the reason of a failed save', async () => {
    await expect(saveSettings(answer(409, { error: 'not saved: read-only system' }))).rejects.toThrow('read-only');
  });
});
