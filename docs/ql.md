# `ql`: esquema tipado y lenguaje de consultas

Feature `ql`, desactivada por defecto. Sin dependencias: lexer, parser y
codificación están escritos a mano, como el resto del crate. El código está en
`src/ql/`, y las medidas, en `tests/ql_bench.rs`.

## 1. La regla

**El coste de una sentencia se ve en su texto.** Cada sentencia se compila una
sola vez a exactamente una primitiva del núcleo, y nada que tenga que leer filas
fuera de un rango de clave compila sin que se escriba explícitamente:

| Sentencia | Primitiva |
|---|---|
| `from t where <todas las columnas de la clave> = ...` | `get` |
| `from t where <prefijo> = ... [and <siguiente> en un rango]` | `scan` de un rango |
| `from t.idx where ...` | `scan` del índice + un `get` por entrada |
| `from t all` | `scan` del espacio entero |
| `... filter <expr>` | el predicado se evalúa en cada fila del rango |
| `insert t (...)` | `put` (+ `get` y entradas de índice si la tabla tiene índices) |
| `delete t where <clave completa>` | `delete` (+ `get` y entradas de índice) |
| `delete t where <rango>` / `delete t all` | `delete_range`, que desengancha subárboles |

No hay planificador. Si `where` nombra una columna que no puede acotar el rango
(una columna que no es de la clave, `!=`, o una columna de la clave sin fijar
las anteriores), `prepare` falla y el mensaje dice que se mueva a `filter`.
`Statement::explain()` devuelve la primitiva en una línea.

## 2. Decisiones, y por qué

1. **Texto analizado en tiempo de ejecución, con sentencias preparadas.** Sirve
   igual al servidor en Rust que a clientes que mandan texto a través de él. Una
   macro de compilación costaría cero al ejecutar, pero un proc-macro arrastra
   `syn`, y el crate no tiene dependencias. El parser corre en `prepare`, nunca
   al ejecutar.
2. **El esquema vive en el programa, no en el fichero**, igual que el extractor
   de un `IndexDef`. Una base escrita con `ql` ocupa los mismos bytes que una
   escrita a mano con la misma codificación: ni cabecera por fila, ni número de
   columnas, ni versión, ni registro en el catálogo. Con miles de bases pequeñas
   abiertas a la vez, eso es lo que manda. El precio es que leer con un esquema
   distinto es un error de quien llama. El decodificador detecta campos
   truncados o mal formados (`Error::Decode`), pero no puede distinguir dos
   esquemas con la misma forma.
3. **Lecturas y escrituras.** `insert` es un upsert. `delete` con un rango usa
   `delete_range`, la operación que más rinde del núcleo.
4. **Fuera del núcleo.** Sin la feature, el núcleo compila exactamente igual: los
   tres ganchos que `ql` necesita (`scan_open`, `delete_range_open` y
   `scoped_end`, para rangos con el extremo superior abierto) son `pub(crate)` y
   van tras `#[cfg(feature = "ql")]`.

## 3. Sintaxis

```text
table req ns 1 key (ts u64, shard u16) {
    status u8
    lat    u32
    path   str
    index by_path ns 2 (path, ts)
}
```

Tipos: `u8`, `u16`, `u32`, `u64`, `i64`, `bool`, `str` y `bytes`. Los espacios de
nombres van de 1 a 127 y no se repiten entre tablas ni índices. `insert` recibe
las columnas en el orden de `Table::columns`: primero las de la clave y después
las demás, en el orden en que se declaran.

```text
from <tabla>[.<índice>] (all | where <conds>) [filter <expr>] [limit <n>]
insert <tabla> (<valor>, ...)
delete <tabla> (all | where <conds>)

conds  := cond (and cond)*
cond   := <col> (= | < | <= | > | >=) <valor> | <col> in <valor>..<valor>
expr   := término (or término)*
término:= factor (and factor)*
factor := not factor | ( expr ) | <col> (= | != | < | <= | > | >=) <valor>
valor  := <entero> | "<texto>" | x"<hex>" | true | false | $<n>
```

`in a..b` es semiabierto, como en Rust. Los comentarios empiezan por `#` o `--`.
Los parámetros (`$1`, `$2`…) se comprueban con su tipo en `prepare` y con su
valor al ejecutar.

## 4. Codificación

**Clave**, conservando el orden para que un prefijo de la clave sea un rango
del árbol: `u8` y `bool` ocupan un byte; `u16`, `u32` y `u64`, big-endian a
ancho fijo; `i64`, big-endian con el bit de signo invertido. `str` y `bytes` van
con cada `0x00` escapado como `0x00 0xFF` y terminados en `0x00 0x00`, salvo en la
última columna de la clave, donde van en crudo porque no los sigue nada.

**Valor**, compacto: `u8` y `bool` en un byte; `u16`, `u32` y `u64` en varint
LEB128; `i64` en varint zigzag; `str` y `bytes`, con la longitud en varint
seguida de los bytes. Las columnas van seguidas, sin nada entre ellas, en el
orden en que se declaran.

**Entradas de índice**: en el espacio del índice, con el valor vacío. La clave
son las columnas del índice, codificadas como columnas de clave no finales,
seguidas de la clave primaria entera de la fila.

## 5. Índices

`ql` mantiene sus índices dentro de la misma transacción de escritura: en cada
`insert` lee la fila anterior, borra sus entradas de índice si han cambiado y
escribe las nuevas. Una tabla con índices no admite un `delete` por rango, por
el mismo motivo por el que el núcleo rechaza `delete_range` en un espacio
indexado: las entradas de índice de las filas borradas quedarían huérfanas.
`prepare` lo rechaza con un mensaje que lo explica.

Quien escriba en el espacio de una tabla `ql` con la API cruda se salta esta
garantía, igual que con cualquier otro índice mantenido fuera del núcleo.

## 6. Medidas

Esquema de `tests/ql_bench.rs`: una tabla de peticiones HTTP con clave
`(ts u64, shard u16)` y 14 columnas de valor, una de ellas `str`. Son 1 000 000
de filas, con páginas de 4 KB, en `--release`. La «API directa» escribe y lee
los mismos bytes a mano, con `put`, `get` y `scan`. Cada cifra es la mejor de
tres pasadas.

| Operación | API directa | `ql` | Diferencia |
|---|---|---|---|
| escritura, por fila | 10,45 µs | 11,10 µs | +6,3 % |
| tamaño del fichero, por fila | 34,14 B | 35,13 B | +2,9 % |
| `get` + leer 1 columna | 7,96 µs | 8,17 µs | +2,6 % |
| scan de un rango, por fila leída | 148,1 ns | 167,5 ns | +13,1 % |
| scan con `for_each`, por fila leída | 148,1 ns | 171,4 ns | +15,7 % |
| scan + `filter`, por fila recorrida | 134,9 ns | 149,9 ns | +11,2 % |
| `prepare` de una sentencia | — | 1,18 µs | — |
| borrar la mitad (`delete_range`), total | 1,13 ms | 1,68 ms | +48,9 % |
| lo mismo, ambos sobre el fichero de `ql` | 1,67 ms | 1,68 ms | +0,4 % |
| escritura con 1 índice, por fila | 66,2 µs | 69,3 µs | +4,7 % |
| tamaño con 1 índice, por fila | 83,04 B | 78,98 B | −4,9 % |
| búsqueda por índice, por fila encontrada | 4,41 µs | 4,48 µs | +1,6 % |

Lectura:

- **Escritura y `get`: entre +2 y +6 %.** Es el coste de codificar la fila
  desde `Value` y de comprobar los parámetros.
- **El byte de más por fila no lo pone la capa, sino la codificación.**
  `client_ip` va en varint, y una IP ocupa casi siempre 5 bytes en lugar de 4.
  Con un índice, `ql` ocupa menos que la versión a mano, porque su entrada de
  índice no lleva valor.
- **El scan cuesta entre un 11 y un 16 % más.** De esa diferencia, en torno a
  un 9 % es el propio recorrido: el resultado del cursor pasa a una `Row` y el
  iterador se la entrega a quien llama. El resto es decodificar la columna,
  que la versión a mano lee en un desplazamiento fijo. La mayor parte del
  tiempo de un scan se va en el núcleo: `PageRef::parse`, `crc32` y
  `Pager::read` vuelven a ejecutarse en cada `Cursor::next`. Ese es el sitio
  donde mejorar, y la mejora alcanzaría a la API directa y a `ql` por igual.
- **El +49 % de la poda viene de la forma del árbol, no de la capa.** Con el
  mismo `delete_range` a mano sobre el fichero escrito por `ql`, la diferencia
  baja a +0,4 %.
- **`prepare` cuesta 1,2 µs.** Se hace una vez por sentencia, nunca en cada
  ejecución.
