// 组合 className：过滤掉 false / null / undefined / 空串。

export type ClassValue = string | false | null | undefined;

export function cn(...values: ClassValue[]): string {
  let result = '';
  for (const value of values) {
    if (value) result = result ? `${result} ${value}` : value;
  }
  return result;
}
