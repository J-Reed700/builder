interface PlanModeHost {
  save: (sessionId: string, on: boolean) => Promise<unknown>;
  /** Whether a turn of the chat goes on. It keeps the mode it began in. */
  working: (sessionId: string) => boolean;
  saved: (sessionId: string, result: unknown) => void;
  failed: (message: string) => void;
  /** Whether the host refused because the chat is busy. */
  isBusy: (error: unknown) => boolean;
  epoch: () => number;
}

const SAVE_TRIES = 5;
const RETRY_MS = 1000;

/**
 * Saves the plan mode with the chat as soon as it is chosen: what goes by the
 * saved mode without a run (an MCP app's tool call) has to follow it. Saves go
 * one after the other, so that the last choice wins.
 */
export class PlanModeSaver {
  private readonly unsaved = new Map<string, { on: boolean; tries: number }>();
  private saves: Promise<void> = Promise.resolve();

  constructor(private readonly host: PlanModeHost) {}

  choose(sessionId: string, on: boolean): void {
    this.unsaved.set(sessionId, { on, tries: 0 });
    void this.flush();
  }

  /** The mode chosen here that the host does not have yet. */
  pending(sessionId: string): boolean | undefined {
    return this.unsaved.get(sessionId)?.on;
  }

  /** A run that carries the plan mode saves it itself. */
  sent(sessionId: string): void {
    this.unsaved.delete(sessionId);
  }

  clear(): void {
    this.unsaved.clear();
  }

  /** Save what is not saved yet; resolves once that was tried. */
  flush(): Promise<void> {
    if (this.unsaved.size > 0) {
      this.saves = this.saves.then(async () => {
        for (const id of [...this.unsaved.keys()]) await this.save(id);
      });
    }
    return this.saves;
  }

  private async save(id: string): Promise<void> {
    const epoch = this.host.epoch();
    for (
      let change = this.unsaved.get(id);
      change && !this.host.working(id);
      change = this.unsaved.get(id)
    ) {
      try {
        const result = await this.host.save(id, change.on);
        if (epoch !== this.host.epoch()) return;
        this.host.saved(id, result);
      } catch (error) {
        if (epoch !== this.host.epoch()) return;
        // Also the answer while a run goes on that this page has not seen
        // start, or that is only just over.
        change.tries += 1;
        if (this.host.isBusy(error) && change.tries < SAVE_TRIES) {
          setTimeout(() => void this.flush(), RETRY_MS);
          return;
        }
        this.host.failed(
          `Plan mode was not saved: ${error instanceof Error ? error.message : String(error)}`,
        );
      }
      if (this.unsaved.get(id) === change) this.unsaved.delete(id);
    }
  }
}
