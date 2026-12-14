const words = (s: string): string => s.toLowerCase().replace(/[^a-z0-9]+/gu, ' ').trim();

export function containsPhrase(text: string, phrase: string): boolean {
  const key = words(phrase);
  return key !== '' && ` ${words(text)} `.includes(` ${key} `);
}

interface Point { wall: number; frame: number }
export const maxGap = 1500;

/** Per input. Losing telemetry is NOT evidence that the banner disappeared. */
export class Evidence {
  private first?: Point | undefined;
  private last?: Point | undefined;
  private latched = false;
  elapsed = 0;

  constructor(private readonly hold: number) {}

  interrupt(): void {
    this.first = this.last = undefined;
    this.elapsed = 0;
  }

  observe(wall: number, frame: number, match: boolean): boolean {
    const last = this.last;
    if (last && (wall <= last.wall || frame <= last.frame || wall - last.wall > maxGap || frame - last.frame > maxGap)) this.interrupt();
    if (match === this.latched) {
      this.interrupt();
      return false;
    }
    this.last = { wall, frame };
    this.first ??= this.last;
    this.elapsed = Math.min(wall - this.first.wall, frame - this.first.frame);
    if (this.elapsed < this.hold) return false;
    this.latched = match;
    this.interrupt();
    return match;
  }
}
