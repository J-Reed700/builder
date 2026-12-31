const { execFileSync } = require('node:child_process');
const { resolve } = require('node:path');

module.exports = () => {
  if (!process.env.BUILDOG_TEST_BINARY) {
    execFileSync('cargo', ['build', '--locked', '--bin', 'buildog'], {
      cwd: resolve(__dirname, '../..'), stdio: 'inherit',
    });
  }
};
