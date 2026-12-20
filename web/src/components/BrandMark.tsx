import type { SVGProps } from 'react';

/**
 * 站点标记：五根微微倾斜的竖条，中间最高、向两侧渐淡。
 * 既像一场直播的弹幕密度，也像织机上并排的经线。
 *
 * 与 LiveLoom-Web 的 BrandMark 保持同一份几何形状：使用 currentColor，
 * 放进蓝色圆角方块里就是站点图标的样子。
 */
export function BrandMark({ size = 24, ...props }: SVGProps<SVGSVGElement> & { size?: number }) {
  return (
    <svg
      width={size}
      height={size}
      viewBox="0 0 24 24"
      fill="currentColor"
      aria-hidden="true"
      {...props}
    >
      <g transform="translate(12 12) skewX(-8) translate(-12 -12)">
        <rect x="2.4" y="7" width="2.6" height="10" rx="1.3" opacity="0.4" />
        <rect x="6.55" y="4" width="2.6" height="16" rx="1.3" opacity="0.7" />
        <rect x="10.7" y="1" width="2.6" height="22" rx="1.3" />
        <rect x="14.85" y="4" width="2.6" height="16" rx="1.3" opacity="0.7" />
        <rect x="19" y="7" width="2.6" height="10" rx="1.3" opacity="0.4" />
      </g>
    </svg>
  );
}
