// The form of a model server (web/src/lib/servers.ts): what it starts with, what
// it sends, and that a saved credential never follows a changed address.
let servers;

beforeAll(async () => {
  servers = await import('../../web/src/lib/servers.ts');
});

const saved = (over = {}) => ({
  name: 'mine',
  api: 'openai',
  base_url: 'https://models.example.com/v1',
  model: 'qwen',
  sign_in: { kind: 'basic' },
  headers: ['X-Tenant'],
  ...over,
});

test('a new server is sent as typed, without spaces around it', () => {
  const draft = {
    ...servers.newDraft(),
    address: ' models.example.com ',
    model: ' qwen ',
    headers: [{ id: 0, name: ' X-Team ', value: 'a', saved: false }],
  };
  expect(servers.formOf(draft, 'mine')).toEqual({
    name: 'mine',
    existing: false,
    api: 'openai',
    base_url: 'models.example.com',
    model: 'qwen',
    sign_in: { kind: 'none' },
    headers: { 'X-Team': 'a' },
  });
  expect(
    servers.formOf({ ...draft, signIn: 'key', key: ' k ' }, 'mine').sign_in,
  ).toEqual({ kind: 'key', key: 'k' });
  // A password may begin or end with a space.
  expect(
    servers.formOf(
      { ...draft, preset: 'ollama', signIn: 'basic', user: ' me ', password: ' p ' },
      'mine',
    ),
  ).toMatchObject({
    preset: 'ollama',
    sign_in: { kind: 'basic', user: 'me', password: ' p ' },
  });
});

test('an edited server keeps what was saved, by not sending it', () => {
  const draft = servers.draftFrom(saved());
  expect(draft).toMatchObject({ signIn: 'saved', useForNew: false, password: '' });
  expect(servers.formOf(draft, 'ignored')).toMatchObject({
    name: 'mine',
    existing: true,
    sign_in: { kind: 'saved' },
    headers: { 'X-Tenant': null },
  });
  expect(servers.draftFrom(saved({ sign_in: { kind: 'none' } })).signIn).toBe('none');
});

test('a saved sign-in and headers stay behind when the address changes servers', () => {
  const at = (address, over) => ({ ...servers.draftFrom(saved(over)), address });
  for (const same of [
    'https://models.example.com/v2',
    'models.example.com/v1',
    '',
    'https://',
  ]) {
    expect(servers.movedElsewhere(at(same))).toBe(false);
  }
  for (const other of [
    'https://evil.example/v1',
    'http://models.example.com/v1',
    'https://models.example.com:8443/v1',
    'evil.example',
  ]) {
    expect(servers.movedElsewhere(at(other))).toBe(true);
  }
  expect(servers.movedElsewhere(servers.newDraft())).toBe(false);
  // With nothing saved there is nothing to leave behind.
  const open = { sign_in: { kind: 'none' }, headers: [] };
  expect(servers.movedElsewhere(at('https://evil.example', open))).toBe(false);

  const moved = at('https://evil.example/v1');
  expect(servers.signInOf(moved)).toBe('basic');
  expect(servers.formOf(moved, '').headers).toEqual({ 'X-Tenant': '' });
  expect(
    servers.signInOf(at('https://evil.example/v1', { sign_in: { kind: 'key' } })),
  ).toBe('key');
  expect(servers.signInOf(at('https://models.example.com/v2'))).toBe('saved');

  // Default schemes match the host: local hosts default to http, others to https.
  expect(
    servers.movedElsewhere(
      at('models.example.com/v2', { base_url: 'http://models.example.com/v1' }),
    ),
  ).toBe(true);
  expect(
    servers.movedElsewhere(
      at('localhost:8080/v2', { base_url: 'https://localhost:8080/v1' }),
    ),
  ).toBe(true);
  expect(
    servers.movedElsewhere(
      at('localhost:8080/v2', { base_url: 'http://localhost:8080/v1' }),
    ),
  ).toBe(false);
  expect(
    servers.movedElsewhere(
      at('192.168.1.5:8080/v2', { base_url: 'http://192.168.1.5:8080/v1' }),
    ),
  ).toBe(false);
  expect(
    servers.movedElsewhere(
      at('[::1]:8080/v2', { base_url: 'http://[::1]:8080/v1' }),
    ),
  ).toBe(false);
  expect(
    servers.movedElsewhere(
      at('[::ffff:10.0.0.1]:8080/v2', {
        base_url: 'http://[::ffff:10.0.0.1]:8080/v1',
      }),
    ),
  ).toBe(false);
  expect(
    servers.movedElsewhere(
      at('[fd12::1]:8080/v2', { base_url: 'http://[fd12::1]:8080/v1' }),
    ),
  ).toBe(false);
  expect(
    servers.movedElsewhere(
      at('[2001:db8::1]:8080/v2', { base_url: 'http://[2001:db8::1]:8080/v1' }),
    ),
  ).toBe(true);
});

test('a name is suggested from the preset or the host, and is free', () => {
  const name = (address, taken = [], preset = '') =>
    servers.suggestedName({ ...servers.newDraft(), address, preset }, taken);
  expect(name('https://models.example.com/v1')).toBe('example');
  expect(name('models.example.com', ['example', 'example-2'])).toBe('example-3');
  expect(name('localhost:8080')).toBe('localhost');
  expect(name('192.168.1.5:8080')).toBe('my-server');
  expect(name('')).toBe('my-server');
  expect(name('https://api.openai.com', [], 'openai')).toBe('openai');
  expect(servers.hostOf('https://models.example.com:8443/v1')).toBe(
    'models.example.com:8443',
  );
  expect(servers.hostOf('https://')).toBe('https://');
});

test('a server that does not answer is described with what to do about it', () => {
  const say = (error, endpoint = 'http://localhost:9') =>
    servers.serverProblem(error, 'home', endpoint);
  expect(say(null)).toBeNull();
  // It may answer chats all the same.
  expect(say('HTTP status client error (404 Not Found)')).toBeNull();
  expect(say('HTTP status client error (401 Unauthorized)').title).toContain(
    'refused the sign-in',
  );
  expect(say('tcp connect error: Connection refused').detail).toContain(
    'Nothing is running at http://localhost:9.',
  );
  expect(say('Connection refused', null).detail).toContain('at its address');
  expect(say('certificate expired')).toEqual({
    title: 'The model server “home” is not answering.',
    detail: 'certificate expired',
  });
});
