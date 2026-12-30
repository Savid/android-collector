package dev.savid.androidcollector;

import android.content.Context;
import android.graphics.*;
import android.view.View;

final class Artwork extends View {
    private static final int[] colors = {0xff2198db, 0xff5961e5, 0xff3978f3};
    final int icon;
    final Paint pen = new Paint(Paint.ANTI_ALIAS_FLAG);

    Artwork(Context c, int icon) {
        super(c);
        this.icon = icon;
    }

    @Override
    protected void onDraw(Canvas c) {
        float w = getWidth(), h = getHeight();
        if (icon == -1) {
            pen.setStyle(Paint.Style.STROKE);
            pen.setStrokeWidth(getResources().getDisplayMetrics().density * 1.25f);
            for (int i = 0; i < 24; ++i) {
                float t = i / 23f;
                pen.setShader(new LinearGradient(w * .28f, 0, w, h,
                        new int[] {0x004750d5, 0xa86c77ff, 0xd475e7d4}, null, Shader.TileMode.CLAMP));
                Path wave = new Path();
                wave.moveTo(.27f * w, h * (1.45f - t * .51f));
                wave.cubicTo(w * (.68f + t * .12f), h * (.98f - 1.76f * t), w * (.59f + t * .3f),
                        h * (.78f + 1.04f * t), w * 1.16f, h * (.04f - .54f * t));
                c.drawPath(wave, pen);
            }
            return;
        }
        c.scale(w / 40f, h / 40f);
        pen.setStrokeCap(Paint.Cap.ROUND);
        pen.setStrokeJoin(Paint.Join.ROUND);
        pen.setStrokeWidth(2.2f);
        pen.setStyle(Paint.Style.FILL);
        pen.setColor(icon < 3 ? colors[icon] : 0xffeff1ff);
        c.drawRoundRect(0, 0, 40, 40, 13, 13, pen);
        pen.setColor(icon < 3 ? Color.WHITE : 0xff4456d7);
        Path p = new Path();
        switch (icon) {
            case 0:
                p.moveTo(8, 19);
                p.lineTo(31, 10);
                p.lineTo(27, 30);
                p.lineTo(17, 23);
                p.lineTo(26, 15);
                p.lineTo(14, 21.5f);
                p.close();
                c.drawPath(p, pen);
                break;
            case 1:
                p.moveTo(11, 13);
                p.quadTo(20, 9, 29, 13);
                p.quadTo(33, 19, 32, 26);
                p.lineTo(26, 29);
                p.lineTo(24, 26);
                p.lineTo(16, 26);
                p.lineTo(14, 29);
                p.lineTo(8, 26);
                p.quadTo(7, 19, 11, 13);
                c.drawPath(p, pen);
                pen.setColor(colors[1]);
                c.drawOval(13.5f, 17.5f, 18, 23, pen);
                c.drawOval(22, 17.5f, 26.5f, 23, pen);
                break;
            case 2:
                c.drawCircle(20, 20, 9, pen);
                p.moveTo(13, 24);
                p.lineTo(11, 29);
                p.lineTo(17, 27);
                c.drawPath(p, pen);
                pen.setStyle(Paint.Style.STROKE);
                pen.setStrokeWidth(1.3f);
                for (int i = 0; i < 16; i++) c.drawArc(8, 8, 32, 32, i * 22.5f, 10, false, pen);
                break;
            default:
                pen.setStyle(Paint.Style.STROKE);
                c.drawCircle(20, 20, 11, pen);
                c.drawOval(15, 9, 25, 31, pen);
                c.drawLine(9, 20, 31, 20, pen);
        }
    }
}
