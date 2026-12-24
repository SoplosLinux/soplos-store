<script lang="ts">
  import { _ } from "svelte-i18n";
  import { fade, scale } from "svelte/transition";
  import { removeQuestion } from "../lib/jobs";

  function onKeydown(e: KeyboardEvent) {
    if (e.key !== "Escape" || !$removeQuestion) return;
    // Only this dialog closes, the page underneath stays.
    e.stopImmediatePropagation();
    $removeQuestion.answer(false);
  }
</script>

<svelte:window on:keydown|capture={onKeydown} />

{#if $removeQuestion}
  {@const question = $removeQuestion}
  {@const values = { name: question.name, count: question.plan.also.length }}
  <div
    class="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4"
    role="presentation"
    transition:fade={{ duration: 120 }}
    on:click|self={() => question.answer(false)}
  >
    <div
      class="w-full max-w-[460px] bg-surface border border-border rounded-xl p-6 shadow-2xl"
      role="dialog"
      aria-modal="true"
      aria-label={$_("removal.title", { values })}
      transition:scale={{ duration: 140, start: 0.96 }}
    >
      <h2 class="text-text-bright font-semibold text-[1.05rem] break-words">{$_("removal.title", { values })}</h2>
      <p class="text-[0.82rem] text-text mt-2">{$_(question.plan.essential ? "removal.essential" : "removal.also", { values })}</p>
      {#if !question.plan.essential}
        <ul class="content-scroll max-h-[240px] overflow-y-auto mt-3 p-2.5 rounded bg-dark border border-border text-[0.75rem] text-text font-mono">
          {#each question.plan.also as name (name)}
            <li class="truncate">{name}</li>
          {/each}
        </ul>
      {/if}
      <div class="flex justify-end gap-2 mt-5 flex-wrap">
        <button class="px-3 py-1.5 rounded border border-border text-text hover:bg-surface-2 text-[0.78rem]" on:click={() => question.answer(false)}>
          {$_(question.plan.essential ? "jobs.close" : "scope.cancel")}
        </button>
        {#if !question.plan.essential}
          <button class="px-3 py-1.5 rounded bg-danger hover:bg-danger/90 text-white text-[0.78rem] font-semibold" on:click={() => question.answer(true)}>
            {$_("removal.confirm")}
          </button>
        {/if}
      </div>
    </div>
  </div>
{/if}
