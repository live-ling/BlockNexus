import { describe, expect, it } from 'vitest';

import { safeSparkReportUrl } from './spark-url';

describe('safeSparkReportUrl', () => {
  it('accepts an official Spark report URL', () => {
    expect(safeSparkReportUrl('https://spark.lucko.me/AbC123')).toBe('https://spark.lucko.me/AbC123');
  });

  it('rejects non-https, non-Spark, and malformed links', () => {
    expect(safeSparkReportUrl('http://spark.lucko.me/AbC123')).toBeNull();
    expect(safeSparkReportUrl('https://evil.example/AbC123')).toBeNull();
    expect(safeSparkReportUrl('https://spark.lucko.me.evil.example/AbC123')).toBeNull();
    expect(safeSparkReportUrl('javascript:alert(1)')).toBeNull();
    expect(safeSparkReportUrl('not a url')).toBeNull();
  });
});
