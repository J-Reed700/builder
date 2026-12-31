const { transformSync } = require('rolldown/experimental');

function runTransform(sourceText, sourcePath) {
  const lang = sourcePath.endsWith('.tsx')
    ? 'tsx'
    : sourcePath.endsWith('.ts')
      ? 'ts'
      : 'jsx';
  const result = transformSync(sourcePath, sourceText, {
    lang,
    jsx: { runtime: 'automatic' },
    sourcemap: true,
  });
  return {
    code: result.code,
    map: result.map ?? null,
  };
}

module.exports = {
  process(sourceText, sourcePath) {
    return runTransform(sourceText, sourcePath);
  },
  async processAsync(sourceText, sourcePath) {
    return runTransform(sourceText, sourcePath);
  },
};
