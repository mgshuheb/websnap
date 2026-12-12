'use client'

import { useState } from 'react'

export default function Counter() {
  const [count, setCount] = useState(0)
  const [note, setNote] = useState('')
  async function click() {
    setCount((c) => c + 1)
    const { describe } = await import('./describe')
    setNote(describe(count + 1))
  }
  return (
    <>
      <button onClick={click}>Clicked {count} times</button>
      <p>{note}</p>
    </>
  )
}
