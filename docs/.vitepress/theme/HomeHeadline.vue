<script setup>
import { nextTick, onBeforeUnmount, onMounted, ref } from 'vue'

// The served HTML always holds the first pair: that sentence is what search engines and readers with reduced motion
// get. After that one word changes at a time, so the sentence reads whole at every moment.
const PAIRS = [
  ['Claude Code', 'your terminal'],
  ['Codex CLI', 'your terminal'],
  ['Claude Code', 'your terminal'],
  ['Claude Code', 'Orca'],
  ['Claude Code', 'Herdr'],
  ['Claude Code', 'Tabby'],
]
const HOLD = 2600
const FADE = 280

const h1 = ref(null)
const words = ref([...PAIRS[0]])
const out = ref([false, false])
const minHeight = ref()
const lastWidth = ref()
let timer, fade, resize, width = 0

// The tallest pair sets the headline's height, so nothing below it moves as the words change.
function reserve() {
  const el = h1.value
  if (!el || el.clientWidth === width) return
  width = el.clientWidth
  const copy = el.cloneNode(true)
  copy.setAttribute('aria-hidden', 'true')
  Object.assign(copy.style, { position: 'absolute', visibility: 'hidden', minHeight: '0', width: `${width}px` })
  el.parentNode.appendChild(copy)
  const slots = copy.querySelectorAll('.rot')
  // The last slot keeps the width of its longest name, so "in" stays on its line when a short one shows.
  slots[1].style.minWidth = '0'
  slots[1].textContent = PAIRS[0][1]
  lastWidth.value = `${Math.ceil(slots[1].getBoundingClientRect().width)}px`
  slots[1].style.minWidth = lastWidth.value
  let tallest = 0
  for (const pair of PAIRS) {
    slots.forEach((s, i) => (s.textContent = pair[i]))
    tallest = Math.max(tallest, copy.offsetHeight)
  }
  copy.remove()
  minHeight.value = `${tallest}px`
}

function show(pair) {
  out.value = pair.map((w, i) => w !== words.value[i])
  fade = setTimeout(() => {
    words.value = [...pair]
    out.value = [false, false]
  }, FADE)
}

onMounted(async () => {
  if (matchMedia('(prefers-reduced-motion: reduce)').matches) return
  await document.fonts?.ready
  await nextTick()
  if (!h1.value) return
  reserve()
  resize = new ResizeObserver(reserve)
  resize.observe(h1.value)
  let i = 0
  timer = setInterval(() => {
    if (document.hidden) return
    i = (i + 1) % PAIRS.length
    show(PAIRS[i])
  }, HOLD)
})
onBeforeUnmount(() => {
  clearInterval(timer)
  clearTimeout(fade)
  resize?.disconnect()
})
</script>

<template>
  <h1 ref="h1" :style="{ minHeight }"><span class="sr">cctabs </span>Make <span class="rot" :class="{ out: out[0] }">{{ words[0] }}</span> aware of the other tabs in <span class="rot" :class="{ out: out[1] }" :style="{ minWidth: lastWidth }">{{ words[1] }}</span></h1>
</template>
