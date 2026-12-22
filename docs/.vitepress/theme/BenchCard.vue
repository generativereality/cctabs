<script setup>
import { computed, onBeforeUnmount, onMounted, ref } from 'vue'
import { CHARTS, MEASURED, TOOLS } from './bench.js'

const at = ref(0)
const card = ref(null)
const drawn = ref(true) // the server draws the bars full; the browser grows them once, when they come into view
let seen

const chart = computed(() => CHARTS[at.value])
const rows = computed(() => {
  const v = chart.value.values
  const max = Math.max(...Object.values(v))
  return Object.keys(v)
    .sort((a, b) => v[a] - v[b])
    .map((id) => ({ id, ...TOOLS[id], value: v[id], note: chart.value.notes[id], width: `${((v[id] / max) * 100).toFixed(2)}%` }))
})
// 2 MB is 2.0 beside a 1.8: one decimal below ten, as in the table.
const mb = (n) => (n > 0 && n < 10 ? n.toFixed(1) : String(n))
const still = () => matchMedia('(prefers-reduced-motion: reduce)').matches

function grow() {
  if (still()) return
  drawn.value = false
  requestAnimationFrame(() => requestAnimationFrame(() => (drawn.value = true)))
}
function pick(i) {
  at.value = i
  grow()
}
function arrow(e) {
  const step = { ArrowRight: 1, ArrowLeft: -1 }[e.key]
  if (!step) return
  e.preventDefault()
  pick((at.value + step + CHARTS.length) % CHARTS.length)
  e.currentTarget.children[at.value].focus()
}

onMounted(() => {
  if (still()) return
  seen = new IntersectionObserver(
    (es) => {
      if (!es[0].isIntersecting) return
      seen.disconnect()
      grow()
    },
    { threshold: 0.35 },
  )
  seen.observe(card.value)
})
onBeforeUnmount(() => seen?.disconnect())
</script>

<template>
  <div ref="card" class="card">
    <div class="tabs" role="tablist" aria-label="What to compare" @keydown="arrow">
      <button
        v-for="(c, i) in CHARTS"
        :id="`tab-${c.key}`"
        :key="c.key"
        type="button"
        role="tab"
        aria-controls="bench"
        :aria-selected="i === at"
        :tabindex="i === at ? 0 : -1"
        @click="pick(i)"
      >{{ c.tab }}</button>
    </div>
    <div id="bench" class="cardbody" role="tabpanel" :aria-labelledby="`tab-${chart.key}`">
      <h2 class="plain">{{ chart.title }}</h2>
      <p class="say">{{ chart.say }}</p>
      <div class="chart" :class="{ in: drawn }">
        <div v-for="(r, i) in rows" :key="chart.key + r.id" class="row" :class="{ us: r.us }">
          <div class="who">{{ r.name }} <span>{{ r.version }}</span></div>
          <div class="track"><div class="bar" :style="{ width: r.width, transitionDelay: `${i * 60}ms` }"></div></div>
          <div class="val">{{ mb(r.value) }} MB<i v-if="r.note">{{ r.note }}</i></div>
        </div>
      </div>
    </div>
    <div class="cardfoot"><span>One Mac, Apple silicon · {{ MEASURED }}</span><a href="#numbers">how it was measured</a></div>
  </div>
</template>
