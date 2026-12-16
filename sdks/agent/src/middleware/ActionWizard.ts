import { randomUUID } from "node:crypto";

import { type Action, type Actions, type Conversation } from "@xmtp/node-sdk";

import type { AgentMiddleware } from "@/core/Agent";
import type { MessageContext } from "@/core/MessageContext";

/** The cancel action ID is generated to guarantee no collision with user-defined action IDs */
const CANCEL_ACTION_ID = randomUUID();

/** User responds by clicking a button (triggers an intent) */
type SelectStep = {
  type: "select";
  id: string;
  description: string;
  actions: Action[];
};

/** User responds by typing a message (sends a text message) */
type TextStep = {
  type: "text";
  id: string;
  description: string;
  isMarkdown: boolean;
};

type ActionWizardStep = SelectStep | TextStep;

type ActionWizardSession = {
  currentStepIndex: number;
  answers: Record<string, string>;
  conversation: Conversation;
};

/** Callback after a user supplies an answer to every wizard step. */
export type ActionWizardCompleteHandler<ContentTypes> = (
  answers: Record<string, string>,
  ctx: MessageContext<unknown, ContentTypes>,
) => Promise<void> | void;

/** Callback when a user cancels or restarts a wizard session. */
export type ActionWizardCancelHandler<ContentTypes> = (
  ctx: MessageContext<unknown, ContentTypes>,
) => Promise<void> | void;

/** Options for cancelling a wizard session. */
export type ActionWizardCancelOptions = {
  /** Custom label for the cancel button (default: "Cancel") */
  label?: string;
  /**
   * Text command that cancels the active session from any step (e.g. "/cancel").
   * Text steps have no cancel button, so without a command they record any
   * reply, including "/cancel", as the answer.
   */
  command?: `/${string}`;
};

/** Configuration for an interactive action wizard. */
export type ActionWizardOptions = {
  /**
   * When true, the wizard sends all steps via DM to the user.
   * Recommended when the user is expected to enter sensitive information
   * (e.g. API keys, passwords) to keep it out of group conversations.
   */
  dm?: boolean;
  /** Enable a cancel button on each select step. Set to `true` for the default label, or pass options to customize the label or add a cancel command. */
  cancel?: boolean | ActionWizardCancelOptions;
};

/**
 * Multi-step interactive wizard using XMTP actions and intents.
 *
 * Supports two step types:
 * - **select** — presents action buttons, the user responds by clicking one (triggers an intent)
 * - **text** — prompts the user for free-text input
 *
 * The wizard activates when a user sends `/{id}` (e.g. `/api-setup`).
 * Sending the command again while a session is active restarts the wizard from the first step.
 * With a `cancel.command`, sending that command cancels the active session from any step.
 */
export class ActionWizard<ContentTypes = unknown> {
  #id: string;
  #dm: boolean;
  #cancelLabel: string | undefined;
  #cancelCommand: string | undefined;
  #steps: ActionWizardStep[] = [];
  #sessions = new Map<string, ActionWizardSession>();
  #completeHandler?: ActionWizardCompleteHandler<ContentTypes>;
  #cancelHandler?: ActionWizardCancelHandler<ContentTypes>;

  /** Create a wizard identified by the slash command `id`. */
  constructor(id: string, options?: ActionWizardOptions) {
    this.#id = id;
    this.#dm = options?.dm ?? false;
    if (options?.cancel) {
      const cancel = typeof options.cancel === "object" ? options.cancel : {};
      this.#cancelLabel = cancel.label ?? "Cancel";
      this.#cancelCommand = cancel.command;
    }
  }

  /** Build the key used to isolate one sender's session in one conversation. */
  static sessionKey(conversationId: string, senderInboxId: string): string {
    return `${conversationId}:${senderInboxId}`;
  }

  /** Build the action id used for a wizard step. */
  static stepKey(wizardId: string, stepId: string): string {
    return `${wizardId}:${stepId}`;
  }

  /** Add a button-selection step. */
  select(
    id: string,
    options: {
      /** Prompt shown with the action buttons. */
      description: string;
      /** Action buttons offered for this step. */
      actions: Action[];
    },
  ): this {
    this.#steps.push({
      type: "select",
      id,
      description: options.description,
      actions: options.actions,
    });
    return this;
  }

  /** Add a free-text step. */
  text(
    id: string,
    options: {
      /** Prompt shown before the user enters text. */
      description: string;
      /** Send the prompt as Markdown when true. */
      isMarkdown?: boolean;
    },
  ): this {
    this.#steps.push({
      type: "text",
      id,
      description: options.description,
      isMarkdown: options.isMarkdown ?? false,
    });
    return this;
  }

  /** Register the callback invoked after the final answer. */
  onComplete(handler: ActionWizardCompleteHandler<ContentTypes>): this {
    this.#completeHandler = handler;
    return this;
  }

  /** Register the callback invoked when a session is cancelled or restarted. */
  onCancel(handler: ActionWizardCancelHandler<ContentTypes>): this {
    this.#cancelHandler = handler;
    return this;
  }

  /** Start or replace the session for the message sender. */
  async start(ctx: MessageContext<unknown, ContentTypes>): Promise<void> {
    const { senderInboxId } = ctx.message;
    const conversation = this.#dm
      ? await ctx.client.conversations.createDm(senderInboxId)
      : ctx.conversation;

    const key = ActionWizard.sessionKey(conversation.id, senderInboxId);
    this.#sessions.set(key, {
      currentStepIndex: 0,
      answers: {},
      conversation,
    });
    await this.#sendCurrentStep(key);
  }

  /** Return whether this sender has an active session in the conversation. */
  isActive(conversationId: string, senderInboxId: string): boolean {
    return this.#sessions.has(
      ActionWizard.sessionKey(conversationId, senderInboxId),
    );
  }

  async #sendCurrentStep(key: string): Promise<void> {
    const session = this.#sessions.get(key);
    if (!session) return;

    const step = this.#steps[session.currentStepIndex];
    if (!step) return;

    if (step.type === "select") {
      const stepActions = this.#cancelLabel
        ? [...step.actions, { id: CANCEL_ACTION_ID, label: this.#cancelLabel }]
        : step.actions;
      const actions: Actions = {
        id: ActionWizard.stepKey(this.#id, step.id),
        description: step.description,
        actions: stepActions,
      };
      await session.conversation.sendActions(actions, { shouldPush: false });
    } else if (step.isMarkdown) {
      await session.conversation.sendMarkdown(step.description, {
        shouldPush: false,
      });
    } else {
      await session.conversation.sendText(step.description, {
        shouldPush: false,
      });
    }
  }

  async #handleCancel(
    key: string,
    ctx: MessageContext<unknown, ContentTypes>,
  ): Promise<void> {
    this.#sessions.delete(key);
    await this.#cancelHandler?.(ctx);
  }

  async #advance(
    key: string,
    ctx: MessageContext<unknown, ContentTypes>,
  ): Promise<void> {
    const session = this.#sessions.get(key);
    if (!session) return;

    session.currentStepIndex++;

    const isComplete = session.currentStepIndex >= this.#steps.length;
    if (isComplete) {
      const answers = { ...session.answers };
      this.#sessions.delete(key);
      await this.#completeHandler?.(answers, ctx);
    } else {
      await this.#sendCurrentStep(key);
    }
  }

  /** Return middleware that starts and advances wizard sessions. */
  middleware(): AgentMiddleware<ContentTypes> {
    return async (ctx, next) => {
      const key = ActionWizard.sessionKey(
        ctx.conversation.id,
        ctx.message.senderInboxId,
      );
      if (ctx.isText() && ctx.content === `/${this.#id}`) {
        if (this.#sessions.has(key)) {
          await this.#handleCancel(key, ctx);
        }
        await this.start(ctx);
        return;
      }

      const session = this.#sessions.get(key);

      if (!session) {
        await next();
        return;
      }

      if (
        this.#cancelCommand &&
        ctx.isText() &&
        ctx.content === this.#cancelCommand
      ) {
        await this.#handleCancel(key, ctx);
        return;
      }

      const step = this.#steps[session.currentStepIndex];
      if (!step) {
        await next();
        return;
      }

      if (ctx.message.content.kind === "intent" && ctx.content) {
        const { id, actionId } = ctx.message.content.value;
        if (this.#cancelLabel && actionId === CANCEL_ACTION_ID) {
          await this.#handleCancel(key, ctx);
          return;
        }
        // Only an intent for the current step's Actions message answers it.
        // Earlier steps' buttons and other wizards' buttons stay in the
        // conversation and pass through to the next middleware.
        if (
          step.type === "select" &&
          id === ActionWizard.stepKey(this.#id, step.id)
        ) {
          session.answers[step.id] = actionId;
          await this.#advance(key, ctx);
          return;
        }
      }

      if (step.type === "text" && ctx.isText() && ctx.content) {
        session.answers[step.id] = ctx.content;
        await this.#advance(key, ctx);
        return;
      }

      await next();
    };
  }
}
