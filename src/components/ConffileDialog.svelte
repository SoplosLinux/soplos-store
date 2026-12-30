<script lang="ts">
  import { _ } from "svelte-i18n";
  import { fade, scale } from "svelte/transition";
  import { conffileQuestions, answerConffile, conffileDiff, type ConffileQuestion } from "../lib/jobs";

  $: question = $conffileQuestions[0] ?? null;

  // The differences are asked for when the user wants to see them, for the question on screen.
  let shownFor: ConffileQuestion | null = null;
  let diff: string | null = null;
  let failed = false;

  $: if (question !== shownFor) {
    shownFor = null;
    diff = null;
    failed = false;
  }

  async function toggleDiff() {
    if (!question) return;
    if (shownFor === question) {
      shownFor = null;
      return;
    }
    const asked = question;
    failed = false;
    diff = null;
    shownFor = asked;
    try {
      const text = await conffileDiff(asked.file);
      if (shownFor === asked) diff = text;
    } catch {
      if (shownFor === asked) failed = true;
    }
  }

  const lineClass = (line: string) => (line.startsWith("+") && !line.startsWith("+++") ? "text-success" : line.startsWith("-") && !line.startsWith("---") ? "text-danger" : "text-text-muted");

  function onKeydown(e: KeyboardEvent) {
    if (e.key !== "Escape" || !question) return;
    // Closing it is not deciding to lose the file of the user: it stays.
    e.stopImmediatePropagation();
    answerConffile(question, true);
  }
</script>

<svelte:window on:keydown|capture={onKeydown} />

{#if question}
  {@const current = question}
  {@const values = { file: current.file }}
  <div class="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4" role="presentation" transition:fade={{ duration: 120 }}>
    <div
      class="w-full max-w-[560px] bg-surface border border-border rounded-xl p-6 shadow-2xl"
      role="dialog"
      aria-modal="true"
      aria-label={$_("conffile.title")}
      transition:scale={{ duration: 140, start: 0.96 }}
    >
      <h2 class="text-text-bright font-semibold text-[1.05rem]">{$_("conffile.title")}</h2>
      <p class="text-[0.82rem] text-text mt-2 break-words">{$_("conffile.text", { values })}</p>
      <p class="text-[0.75rem] text-text-muted mt-2 break-words">{$_("conffile.hint", { values })}</p>

      {#if shownFor === current}
        <div class="content-scroll max-h-[260px] overflow-auto mt-3 p-2.5 rounded bg-dark border border-border text-[0.72rem] font-mono whitespace-pre">
          {#if failed}
            <span class="text-text-muted">{$_("conffile.diffError")}</span>
          {:else if diff === null}
            <span class="text-text-muted">{$_("conffile.diffLoading")}</span>
          {:else if diff.trim() === ""}
            <span class="text-text-muted">{$_("conffile.diffSame")}</span>
          {:else}
            {#each diff.split("\n") as line}<div class={lineClass(line)}>{line}</div>{/each}
          {/if}
        </div>
      {/if}

      <div class="flex justify-between items-center gap-2 mt-5 flex-wrap">
        <button class="px-3 py-1.5 rounded border border-border text-text hover:bg-surface-2 text-[0.78rem]" on:click={toggleDiff}>
          {$_(shownFor === current ? "conffile.hideDiff" : "conffile.showDiff")}
        </button>
        <div class="flex gap-2 flex-wrap">
          <button class="px-3 py-1.5 rounded border border-border text-text hover:bg-surface-2 text-[0.78rem]" on:click={() => answerConffile(current, false)}>
            {$_("conffile.install")}
          </button>
          <!-- svelte-ignore a11y-autofocus -->
          <button autofocus class="px-3 py-1.5 rounded bg-primary hover:bg-primary-hover text-white text-[0.78rem] font-semibold" on:click={() => answerConffile(current, true)}>
            {$_("conffile.keep")}
          </button>
        </div>
      </div>
    </div>
  </div>
{/if}
