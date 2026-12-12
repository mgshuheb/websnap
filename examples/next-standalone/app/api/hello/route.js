export const dynamic = 'force-dynamic'

export function GET() {
  return Response.json({ message: 'hello', at: Date.now() })
}
