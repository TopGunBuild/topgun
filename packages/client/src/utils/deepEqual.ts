import { sameContent } from '@topgunbuild/core';

/** Whether a row is unchanged: the same object, or one with the same data. */
export const deepEqual = (a: unknown, b: unknown): boolean => a === b || sameContent(a, b);
