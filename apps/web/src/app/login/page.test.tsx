 
 

import { render, screen, fireEvent, waitFor } from '@testing-library/react'
import '@testing-library/jest-dom'
import { describe, it, expect, vi, beforeEach } from 'vitest'
import LoginPage from './page'
import { useRouter } from 'next/navigation'
import { apiFetch } from '@/lib/api'

// Mock the next/navigation useRouter
vi.mock('next/navigation', () => ({
  useRouter: vi.fn(),
}))

// Mock the api library
vi.mock('@/lib/api', () => ({
  getApiBase: vi.fn(() => Promise.resolve('http://localhost:3000/api')),
  getSavedApiBaseUrl: vi.fn(() => 'http://127.0.0.1:3001/api'),
  saveApiBaseUrl: vi.fn(),
  apiFetch: vi.fn(),
}))

describe('LoginPage', () => {
  const mockPush = vi.fn()
  const mockRefresh = vi.fn()

  beforeEach(() => {
    vi.clearAllMocks()
    const store: Record<string, string> = {}
    vi.stubGlobal('localStorage', {
      getItem: (k: string) => store[k] ?? null,
      setItem: (k: string, v: string) => { store[k] = String(v) },
      removeItem: (k: string) => { delete store[k] },
      clear: () => { Object.keys(store).forEach((k) => delete store[k]) },
    })
    ;(useRouter as any).mockReturnValue({
      push: mockPush,
      refresh: mockRefresh,
    })
    
    // Reset apiFetch mock
    ;(apiFetch as any).mockReset()
  })

  it('renders login form elements', () => {
    render(<LoginPage />)
    
    expect(screen.getByRole('heading', { name: /Sign in to Duffle/i })).toBeInTheDocument()
    expect(screen.getByLabelText(/Email/i)).toBeInTheDocument()
    expect(screen.getByLabelText(/Password/i)).toBeInTheDocument()
    expect(screen.getByRole('button', { name: /Sign in/i })).toBeInTheDocument()
  })

  it('shows error message on failed login', async () => {
    ;(apiFetch as any).mockRejectedValueOnce(new Error('Invalid credentials'))

    render(<LoginPage />)
    
    fireEvent.change(screen.getByLabelText(/Email/i), { target: { value: 'test@example.com' } })
    fireEvent.change(screen.getByLabelText(/Password/i), { target: { value: 'wrongpassword' } })
    fireEvent.click(screen.getByRole('button', { name: /Sign in/i }))

    await waitFor(() => {
      expect(screen.getByText(/Invalid credentials/i)).toBeInTheDocument()
    })
    expect(mockPush).not.toHaveBeenCalled()
  })

  it('redirects to home on successful login', async () => {
    ;(apiFetch as any).mockResolvedValueOnce({ access_token: 'fake-jwt-token' })

    render(<LoginPage />)
    
    fireEvent.change(screen.getByLabelText(/Email/i), { target: { value: 'admin@example.com' } })
    fireEvent.change(screen.getByLabelText(/Password/i), { target: { value: 'correctpassword' } })
    fireEvent.click(screen.getByRole('button', { name: /Sign in/i }))

    await waitFor(() => {
      expect(mockPush).toHaveBeenCalledWith('/')
      expect(mockRefresh).toHaveBeenCalled()
    })
  })
})
