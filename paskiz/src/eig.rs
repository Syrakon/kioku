//! Valores y vectores propios de una matriz simétrica: reducción de
//! Householder a tridiagonal y QL con desplazamientos implícitos
//! (`tred2` + `tqli`, Numerical Recipes 3.ª ed., §11.4–11.5). En f64.

use crate::Error;

const MAX_ITER: usize = 60;

/// Descompone la matriz simétrica `a` de `n × n`, en fila. Devuelve los
/// valores propios de mayor a menor y, en fila, el vector propio de cada uno.
pub fn simetrica(a: &[f64], n: usize) -> Result<(Vec<f64>, Vec<f64>), Error> {
    if n == 0 || a.len() != n * n { return Err(Error::Longitud { esperada: n * n, real: a.len() }); }
    let mut z = a.to_vec();
    let (mut d, mut e) = (vec![0f64; n], vec![0f64; n]);
    tred2(&mut z, n, &mut d, &mut e);
    // tqli trabaja sobre columnas de `z`; traspuesta, cada vector es una fila
    // contigua y las rotaciones recorren memoria seguida.
    let mut zt = vec![0f64; n * n];
    for i in 0..n { for j in 0..n { zt[j * n + i] = z[i * n + j]; } }
    tqli(&mut d, &mut e, &mut zt, n)?;
    let mut orden: Vec<usize> = (0..n).collect();
    orden.sort_by(|&x, &y| d[y].total_cmp(&d[x]));
    let valores = orden.iter().map(|&i| d[i]).collect();
    let vectores = orden.iter().flat_map(|&i| zt[i * n..(i + 1) * n].iter().copied()).collect();
    Ok((valores, vectores))
}

fn tred2(z: &mut [f64], n: usize, d: &mut [f64], e: &mut [f64]) {
    for i in (1..n).rev() {
        let l = i - 1;
        let mut h = 0.0;
        if l > 0 {
            let scale: f64 = (0..i).map(|k| z[i * n + k].abs()).sum();
            if scale == 0.0 {
                e[i] = z[i * n + l];
            } else {
                for k in 0..i { z[i * n + k] /= scale; h += z[i * n + k] * z[i * n + k]; }
                let f = z[i * n + l];
                let g = if f >= 0.0 { -h.sqrt() } else { h.sqrt() };
                e[i] = scale * g;
                h -= f * g;
                z[i * n + l] = f - g;
                let mut f = 0.0;
                for j in 0..i {
                    z[j * n + i] = z[i * n + j] / h;
                    let mut g = 0.0;
                    for k in 0..=j { g += z[j * n + k] * z[i * n + k]; }
                    for k in j + 1..i { g += z[k * n + j] * z[i * n + k]; }
                    e[j] = g / h;
                    f += e[j] * z[i * n + j];
                }
                let hh = f / (h + h);
                for j in 0..i {
                    let f = z[i * n + j];
                    let g = e[j] - hh * f;
                    e[j] = g;
                    for k in 0..=j { z[j * n + k] -= f * e[k] + g * z[i * n + k]; }
                }
            }
        } else {
            e[i] = z[i * n + l];
        }
        d[i] = h;
    }
    d[0] = 0.0;
    e[0] = 0.0;
    for i in 0..n {
        if d[i] != 0.0 {
            for j in 0..i {
                let g: f64 = (0..i).map(|k| z[i * n + k] * z[k * n + j]).sum();
                for k in 0..i { z[k * n + j] -= g * z[k * n + i]; }
            }
        }
        d[i] = z[i * n + i];
        z[i * n + i] = 1.0;
        for j in 0..i { z[j * n + i] = 0.0; z[i * n + j] = 0.0; }
    }
}

/// QL implícito sobre la tridiagonal (`d`, `e`). `zt` trae en fila las
/// columnas de la matriz de Householder y sale con los vectores propios.
fn tqli(d: &mut [f64], e: &mut [f64], zt: &mut [f64], n: usize) -> Result<(), Error> {
    for i in 1..n { e[i - 1] = e[i]; }
    e[n - 1] = 0.0;
    for l in 0..n {
        let mut iter = 0;
        loop {
            let mut m = l;
            while m < n - 1 {
                let dd = d[m].abs() + d[m + 1].abs();
                if e[m].abs() <= f64::EPSILON * dd { break; }
                m += 1;
            }
            if m == l { break; }
            iter += 1;
            if iter > MAX_ITER { return Err(Error::Convergencia); }
            let mut g = (d[l + 1] - d[l]) / (2.0 * e[l]);
            let mut r = g.hypot(1.0);
            g = d[m] - d[l] + e[l] / (g + r.copysign(g));
            let (mut s, mut c, mut p) = (1.0f64, 1.0f64, 0.0f64);
            let mut cortado = false;
            for i in (l..m).rev() {
                let f = s * e[i];
                let b = c * e[i];
                r = f.hypot(g);
                e[i + 1] = r;
                if r == 0.0 {
                    d[i + 1] -= p;
                    e[m] = 0.0;
                    cortado = true;
                    break;
                }
                s = f / r;
                c = g / r;
                g = d[i + 1] - p;
                r = (d[i] - g) * s + 2.0 * c * b;
                p = s * r;
                d[i + 1] = g + p;
                g = c * r - b;
                let (a, bb) = zt.split_at_mut((i + 1) * n);
                let (fi, fi1) = (&mut a[i * n..], &mut bb[..n]);
                for (zi, zi1) in fi.iter_mut().zip(fi1.iter_mut()) {
                    let f = *zi1;
                    *zi1 = s * *zi + c * f;
                    *zi = c * *zi - s * f;
                }
            }
            if cortado { continue; }
            d[l] -= p;
            e[l] = g;
            e[m] = 0.0;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_por_v_es_lambda_por_v_y_los_vectores_son_ortonormales() {
        let n = 9;
        // Simétrica con valores repetidos y negativos.
        let mut a = vec![0f64; n * n];
        for i in 0..n { for j in 0..=i {
            let x = (((i * 7 + j * 3) % 11) as f64 - 5.0) / 3.0;
            a[i * n + j] = x;
            a[j * n + i] = x;
        } }
        let (l, v) = simetrica(&a, n).unwrap();
        assert!(l.windows(2).all(|w| w[0] >= w[1]));
        for k in 0..n {
            let vk = &v[k * n..(k + 1) * n];
            for i in 0..n {
                let av: f64 = (0..n).map(|j| a[i * n + j] * vk[j]).sum();
                assert!((av - l[k] * vk[i]).abs() < 1e-9, "k = {k}");
            }
            for m in 0..n {
                let p: f64 = (0..n).map(|j| vk[j] * v[m * n + j]).sum();
                assert!((p - if m == k { 1.0 } else { 0.0 }).abs() < 1e-9);
            }
        }
    }

    #[test]
    fn diagonal_y_uno_por_uno() {
        let (l, _) = simetrica(&[2.0, 0.0, 0.0, 5.0], 2).unwrap();
        assert_eq!(l, [5.0, 2.0]);
        let (l, v) = simetrica(&[3.0], 1).unwrap();
        assert_eq!((l, v), (vec![3.0], vec![1.0]));
    }
}
