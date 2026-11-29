/**
 * Centralized configuration for k6 load tests
 *
 * This module provides shared defaults and utilities across all scenarios.
 */

import { hmac } from 'k6/crypto';
import encoding from 'k6/encoding';

// Default configuration values
export const defaults = {
  WS_URL: 'ws://localhost:8080',
  HOLD_TIME: 5000,
  OPS_PER_SECOND: 10,
  BATCH_SIZE: 5,
  MAPS_PER_VU: 5,
  WRITER_PERCENTAGE: 10,
  WRITES_PER_SECOND: 5,
  READER_PERCENTAGE: 70,
  WRITE_RATE: 10,
  MAPS_COUNT: 20,
};

/**
 * Get configuration value from environment or default
 * @param {string} key - Configuration key
 * @param {any} defaultValue - Default value if not in environment
 * @returns {any} Configuration value
 */
export function getConfig(key, defaultValue) {
  const envValue = __ENV[key];
  if (envValue === undefined || envValue === null) {
    return defaultValue !== undefined ? defaultValue : defaults[key];
  }

  // Parse integers for numeric configs
  if (typeof defaultValue === 'number' || typeof defaults[key] === 'number') {
    return parseInt(envValue, 10);
  }

  return envValue;
}

/**
 * Get WebSocket URL from environment or default
 * @returns {string} WebSocket URL
 */
export function getWsUrl() {
  return getConfig('WS_URL', defaults.WS_URL);
}

/**
 * Base64URL encode (for JWT-like tokens)
 * @param {string} str - String to encode
 * @returns {string} Base64URL encoded string
 */
export function base64UrlEncode(str) {
  const chars = 'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_';
  let result = '';
  const bytes = [];

  for (let i = 0; i < str.length; i++) {
    bytes.push(str.charCodeAt(i));
  }

  for (let i = 0; i < bytes.length; i += 3) {
    const b1 = bytes[i];
    const b2 = bytes[i + 1] || 0;
    const b3 = bytes[i + 2] || 0;

    result += chars[b1 >> 2];
    result += chars[((b1 & 3) << 4) | (b2 >> 4)];
    result += i + 1 < bytes.length ? chars[((b2 & 15) << 2) | (b3 >> 6)] : '';
    result += i + 2 < bytes.length ? chars[b3 & 63] : '';
  }

  return result;
}

/**
 * Generate a mock JWT token for testing
 *
 * WARNING: This creates mock tokens that won't pass real JWT verification.
 * For a server that verifies tokens, set JWT_SECRET to its secret and use
 * getAuthToken, which signs real tokens.
 *
 * @param {string} userId - User ID
 * @param {string[]} roles - User roles
 * @returns {string} Mock JWT token
 */
export function generateMockToken(userId, roles = ['USER']) {
  const header = JSON.stringify({ alg: 'HS256', typ: 'JWT' });
  const payload = JSON.stringify({
    userId: userId,
    roles: roles,
    sub: userId,
    iat: Math.floor(Date.now() / 1000),
    exp: Math.floor(Date.now() / 1000) + 3600,
  });

  return `${base64UrlEncode(header)}.${base64UrlEncode(payload)}.mock-signature`;
}

/**
 * Get an auth token for one VU, signed (HS256) with the JWT_SECRET env var
 *
 * Each VU gets its own `sub` (`${prefix}-vu-${vuId}`): the server keeps one op
 * budget per subject, shared by all of that subject's connections, so VUs that
 * shared one token would share one budget and throttle the run.
 *
 * @param {number} vuId - Virtual User ID
 * @param {string} prefix - Prefix of the token's `sub`
 * @param {string[]} roles - User roles
 * @returns {string} JWT token, valid for 24 hours
 * @throws {Error} if JWT_SECRET is not provided
 */
export function getAuthToken(vuId, prefix = 'k6', roles = ['USER', 'ADMIN']) {
  const secret = __ENV.JWT_SECRET;
  if (!secret) {
    throw new Error(
      'JWT_SECRET environment variable is required: the secret of the server under test.\n' +
      'Or run tests with: pnpm test:k6:smoke (uses JWT_SECRET, default test-e2e-secret)'
    );
  }
  const now = Math.floor(Date.now() / 1000);
  const header = encoding.b64encode(JSON.stringify({ alg: 'HS256', typ: 'JWT' }), 'rawurl');
  const payload = encoding.b64encode(
    JSON.stringify({ sub: `${prefix}-vu-${vuId}`, roles: roles, iat: now, exp: now + 24 * 3600 }),
    'rawurl'
  );
  const signature = hmac('sha256', secret, `${header}.${payload}`, 'base64rawurl');
  return `${header}.${payload}.${signature}`;
}

/**
 * Log test configuration header
 *
 * @param {string} testName - Name of the test
 * @param {Object} config - Configuration object to display
 */
export function logTestHeader(testName, config = {}) {
  console.log('='.repeat(60));
  console.log(testName);
  console.log('='.repeat(60));

  Object.entries(config).forEach(([key, value]) => {
    console.log(`${key}: ${value}`);
  });

  console.log('');
}

/**
 * Ensure results directory path for handleSummary
 * Note: k6 will create parent directories automatically
 *
 * @param {string} filename - Output filename
 * @returns {string} Full path to results file
 */
export function getResultsPath(filename) {
  return `tests/k6/results/${filename}`;
}

export default {
  defaults,
  getConfig,
  getWsUrl,
  getAuthToken,
  generateMockToken,
  base64UrlEncode,
  logTestHeader,
  getResultsPath,
};
