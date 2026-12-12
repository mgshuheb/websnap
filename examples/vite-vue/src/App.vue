<script setup>
import { ref } from 'vue'
const count = ref(0)
</script>

<template>
  <main>
    <h1>Vue release</h1>
    <button @click="count++">Clicked {{ count }} times</button>
  </main>
</template>

<style scoped>
main { font-family: system-ui, sans-serif; margin: 4rem auto; max-width: 40rem; }
</style>
