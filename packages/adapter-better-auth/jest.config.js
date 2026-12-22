module.exports = {
  preset: 'ts-jest',
  testEnvironment: 'node',
  roots: ['<rootDir>/src'],
  // better-auth ships ES modules only (.mjs), and Jest runs CommonJS: compile them.
  transformIgnorePatterns: [
    '^(?!.*/node_modules/(@noble|jose|kysely|nanostores|better-call|defu)/).*\\.(js|cjs)$',
  ],
  transform: {
    '^.+\\.tsx?$': 'ts-jest',
    '^.+\\.m?js$': '<rootDir>/jest.esm-transform.cjs',
  },
  moduleFileExtensions: ['ts', 'tsx', 'js', 'jsx', 'mjs', 'cjs', 'json', 'node'],
  moduleNameMapper: {
    '^@topgunbuild/client$': '<rootDir>/../client/src/index.ts',
    '^@topgunbuild/core$': '<rootDir>/../core/src/index.ts',
  },
  // Coverage configuration
  collectCoverageFrom: [
    'src/**/*.ts',
    '!src/**/*.test.ts',
    '!src/**/__tests__/**',
    '!src/**/index.ts',
  ],
  coverageDirectory: 'coverage',
  coverageReporters: ['text', 'text-summary', 'html', 'lcov'],
  coverageThreshold: {
    global: {
      lines: 70,
      branches: 60,
      functions: 60,
      statements: 70,
    },
  },
};
