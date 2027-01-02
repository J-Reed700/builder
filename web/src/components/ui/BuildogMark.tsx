import type { SVGProps } from 'react';
import { cn } from './cn';

/**
 * Dual-theme machined Buildog squircle emblem.
 * Automatically adapts between anodized dark obsidian and frosted platinum ceramic
 * via CSS design tokens — zero hardcoded dark tile on Light mode.
 */
export function BuildogMark({
  className = 'w-7 h-7',
  ...props
}: SVGProps<SVGSVGElement>) {
  return (
    <svg
      viewBox="0 0 96 96"
      aria-hidden="true"
      className={cn('buildog-mark shrink-0 select-none', className)}
      {...props}
    >
      {/* Dual-theme machined squircle chassis */}
      <rect
        width="96"
        height="96"
        rx="22"
        className="fill-[oklch(0.175_0.008_260)] [html[data-theme='light']_&]:fill-[oklch(0.955_0.007_255)]"
      />
      <rect
        x="1.5"
        y="1.5"
        width="93"
        height="93"
        rx="20.5"
        fill="none"
        strokeWidth="2"
        className="stroke-white/15 [html[data-theme='light']_&]:stroke-black/12"
      />
      {/* Top machined specular bevel */}
      <path
        d="M22 3h52"
        strokeWidth="1.5"
        strokeLinecap="round"
        className="stroke-white/25 [html[data-theme='light']_&]:stroke-white/95"
      />
      {/* Ears & Head (accent-harmonized) */}
      <path
        d="M27 27 15 22q-3 12 5 21ZM69 27l12-5q3 12-5 21Z"
        fill="var(--studio-accent)"
        stroke="var(--studio-accent)"
        strokeWidth="4"
        strokeLinejoin="round"
      />
      <path
        d="M30 22h36q12 0 12 14v5q0 11-10 14H28Q18 52 18 41v-5q0-14 12-14Z"
        fill="var(--studio-accent)"
      />
      {/* Eyes */}
      <circle
        cx="33"
        cy="41"
        r="4.5"
        className="fill-[oklch(0.14_0.01_260)]"
      />
      <circle
        cx="63"
        cy="41"
        r="4.5"
        className="fill-[oklch(0.14_0.01_260)]"
      />
      {/* Snout */}
      <path
        d="M48 46c-20 0-32 7-32 18 0 8 6 13 15 13h34c9 0 15-5 15-13 0-11-12-18-32-18Z"
        className="fill-[oklch(0.96_0.008_260)] [html[data-theme='light']_&]:fill-white"
      />
      {/* Nose */}
      <path
        d="M41 50h14q3 0 1 3l-5 5q-3 2-6 0l-5-5q-2-3 1-3Z"
        className="fill-[oklch(0.15_0.01_260)]"
      />
      {/* Mouth */}
      <path
        d="M48 58v6M28 69q10-5 20-5t20 5"
        fill="none"
        strokeWidth="4"
        strokeLinecap="round"
        strokeLinejoin="round"
        className="stroke-[oklch(0.15_0.01_260)]"
      />
      {/* Fangs */}
      <path
        d="m34 65 3.5-7 3.5 6ZM62 65l-3.5-7-3.5 6Z"
        fill="#ffffff"
        strokeWidth="2"
        strokeLinejoin="round"
        className="stroke-[oklch(0.15_0.01_260)]"
      />
    </svg>
  );
}
