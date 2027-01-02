/**
 * Items in the order of `compare`, in one array. Changes are only noted; the next
 * read puts them in place, a few by binary search, many by sorting once.
 *
 * An item's place must not change while it is in the list: to move one, remove it and
 * add another object.
 */
export class SortedList<T> {
  private sorted: T[] = [];
  private added: T[] = [];
  private removed = new Set<T>();

  constructor(private readonly compare: (a: T, b: T) => number) {}

  add(item: T): void {
    this.added.push(item);
  }

  remove(item: T): void {
    this.removed.add(item);
  }

  /** The items in order. The array is the list's own: read it, do not keep it. */
  items(): readonly T[] {
    const { added, removed } = this;
    if (added.length + removed.size > 256) {
      this.sorted = this.sorted
        .concat(added)
        .filter((item) => !removed.has(item))
        .sort(this.compare);
    } else {
      // First the added ones: an item may have been added and removed since the last read.
      for (const item of added) this.sorted.splice(this.placeOf(item), 0, item);
      // By identity: an added item may compare equal to the one it replaces.
      for (const item of removed) {
        const index = this.sorted.indexOf(item, this.placeOf(item));
        if (index >= 0) this.sorted.splice(index, 1);
      }
    }
    this.added = [];
    removed.clear();
    return this.sorted;
  }

  /** The index of the first item that is not before `item`. */
  private placeOf(item: T): number {
    let low = 0;
    let high = this.sorted.length;
    while (low < high) {
      const middle = (low + high) >> 1;
      if (this.compare(this.sorted[middle], item) < 0) low = middle + 1;
      else high = middle;
    }
    return low;
  }
}
