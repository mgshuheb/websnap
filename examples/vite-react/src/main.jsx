import { StrictMode, useState } from 'react'
import { createRoot } from 'react-dom/client'
import './style.css'
import logo from './logo.svg'

function App() {
  const [count, setCount] = useState(0)
  const [note, setNote] = useState('')
  async function click() {
    setCount((c) => c + 1)
    // Code-split chunk, loaded on demand.
    const { describe } = await import('./describe.js')
    setNote(describe(count + 1))
  }
  return (
    <main>
      <img src={logo} alt="logo" width="32" height="32" />
      <h1>React release</h1>
      <p>Mode: {import.meta.env.MODE}</p>
      <button onClick={click}>Clicked {count} times</button>
      <p>{note}</p>
    </main>
  )
}

createRoot(document.getElementById('root')).render(
  <StrictMode>
    <App />
  </StrictMode>,
)
