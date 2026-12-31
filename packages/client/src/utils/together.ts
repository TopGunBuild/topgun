/** What `together` needs of a map. */
interface Holdable {
  hold(): () => void;
}

/**
 * Runs `change` and then tells the listeners of each of the maps once of everything it did to
 * that map, also if it throws. It must not await, see `LWWMap.hold`.
 */
export function together<T>(maps: Iterable<Holdable>, change: () => T): T {
  const releases = Array.from(maps, (map) => map.hold());
  try {
    return change();
  } finally {
    for (const release of releases) release();
  }
}
