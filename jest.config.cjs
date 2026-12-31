module.exports = {
  watchman: false,
  testEnvironment: 'jsdom',
  testEnvironmentOptions: { url: 'http://localhost/' },
  setupFilesAfterEnv: ['<rootDir>/tests/web/setup-jest.cjs'],
  testMatch: ['<rootDir>/tests/web/**/*.test.cjs', '<rootDir>/tests/desktop/**/*.test.cjs'],
  transform: {
    '^.+\\.tsx?$': '<rootDir>/tests/web/ts-transformer.cjs',
  },
  extensionsToTreatAsEsm: ['.ts', '.tsx'],
  moduleNameMapper: {
    '\\.css$': '<rootDir>/tests/web/css-stub.cjs',
    '^@/(.*)$': '<rootDir>/web/src/$1',
  },
  collectCoverageFrom: [
    'web/src/lib/**/*.{ts,tsx}',
    '!web/src/lib/types.ts',
  ],
  coverageDirectory: 'coverage/web',
  coverageReporters: ['text', 'html', 'lcov', 'json-summary', 'json'],
  coverageThreshold: {
    global: { statements: 99, branches: 94, functions: 100, lines: 100 },
  },
  clearMocks: true,
  restoreMocks: true,
};
