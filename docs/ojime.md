# `ojime`: esquema tipado y lenguaje de consultas

Feature `ojime`, desactivada por defecto. Sin dependencias: lexer, parser y
codificación están escritos a mano, como el resto del crate. El código está en
`src/ojime/`, y las medidas, en `tests/ojime_bench.rs`.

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
2. **El esquema se declara en el programa, y el fichero guarda una
   descripción por tabla.** Las filas no llevan nada de más: ni cabecera, ni
   número de columnas, ni versión. Con miles de bases pequeñas abiertas a la
   vez, eso es lo que manda. Lo que sí se guarda es un registro en el
   catálogo del núcleo por cada tabla y por cada índice, unas decenas de bytes
   por base en total. `Schema::attach` lo escribe la primera vez y, en las
   siguientes, lo compara byte a byte con el esquema declarado. Ver §5.
3. **Lecturas y escrituras.** `insert` es un upsert. `delete` con un rango usa
   `delete_range`, la operación que más rinde del núcleo.
4. **Fuera del núcleo.** Sin la feature, el núcleo compila exactamente igual: los
   tres ganchos que `ojime` necesita (`scan_open`, `delete_range_open` y
   `scoped_end`, para rangos con el extremo superior abierto) son `pub(crate)` y
   van tras `#[cfg(feature = "ojime")]`.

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

## 5. Esquema en el fichero e índices

```rust
let schema = Schema::parse(SRC)?;
schema.attach(&db)?;            // una vez por apertura
let q = schema.prepare("from req where ts >= $1")?;
```

**`attach`.** Cada tabla y cada índice reclaman su espacio de claves en el
catálogo del núcleo, bajo la clave `[0x80, ns]` de `CATALOG_NS`. El valor
describe la tabla: nombre, columnas con su tipo y su nombre, longitud de la
clave e índices. La primera llamada escribe todas las reclamaciones en una
sola transacción, y solo sobre espacios vacíos: así los índices cubren todas
las filas desde el principio. Las siguientes las comparan y fallan con
`ojime::Error::Schema` ante cualquier diferencia: un tipo cambiado, una columna
renombrada o un índice de más o de menos. `ojime` no migra esquemas. Añadir una
tabla nueva sí se puede: se reclama solo esa. Si todo está ya reclamado,
`attach` solo lee, así que funciona también sobre una base que no se puede
escribir.

Una sentencia comprueba en cada ejecución, no en cada fila, que su tabla está
adjunta a esa base con el mismo registro. Si no lo está, falla con
`Error::Schema`. Esa comprobación toma un candado y compara unas decenas de
bytes.

**El núcleo protege lo reclamado.** `put`, `delete` y `delete_range` crudos
sobre un espacio reclamado fallan con `kioku::Error::NamespaceOwned`, tanto en
el de una tabla como en el de uno de sus índices. Leer con la API cruda sigue
permitido. El núcleo lo decide contra el catálogo en disco, igual que
`IndexNotDeclared`, así que rige también en un proceso que no llama a `attach`
o que se compiló sin la feature `ojime`. La única excepción son versiones de
kioku anteriores a este cambio, que no conocen esas claves.

**Índices.** `ojime` los mantiene dentro de la misma transacción de escritura: en
cada `insert` lee la fila anterior, borra sus entradas de índice si han
cambiado y escribe las nuevas. Como nada más puede escribir en esos espacios,
las filas y sus entradas de índice solo cambian juntas. Una tabla con índices
no admite un `delete` por rango, por el mismo motivo por el que el núcleo
rechaza `delete_range` en un espacio indexado: las entradas de índice de las
filas borradas quedarían huérfanas. `prepare` lo rechaza con un mensaje que lo
explica.

## 6. Medidas

Esquema de `tests/ojime_bench.rs`: una tabla de peticiones HTTP con clave
`(ts u64, shard u16)` y 14 columnas de valor, una de ellas `str`. Son 1 000 000
de filas, con páginas de 4 KB, en `--release`. La «API directa» escribe y lee
los mismos bytes a mano, con `put`, `get` y `scan`. Cada cifra es la mejor de
tres pasadas.

| Operación | API directa | `ojime` | Diferencia |
|---|---|---|---|
| escritura, por fila | 10,41 µs | 11,02 µs | +5,9 % |
| tamaño del fichero, por fila | 34,14 B | 35,15 B | +3,0 % |
| `get` + leer 1 columna | 7,92 µs | 8,02 µs | +1,2 % |
| scan de un rango, por fila leída | 145,0 ns | 165,9 ns | +14,4 % |
| scan con `for_each`, por fila leída | 145,0 ns | 161,6 ns | +11,4 % |
| scan + `filter`, por fila recorrida | 128,2 ns | 148,4 ns | +15,7 % |
| `prepare` de una sentencia | — | 1,22 µs | — |
| borrar la mitad (`delete_range`), total | 1,17 ms | 1,72 ms | +47,3 % |
| lo mismo, a mano sobre una copia de las filas de `ojime` | 1,65 ms | 1,72 ms | +4,0 % |
| escritura con 1 índice, por fila | 64,2 µs | 68,0 µs | +5,9 % |
| tamaño con 1 índice, por fila | 83,04 B | 79,05 B | −4,8 % |
| búsqueda por índice, por fila encontrada | 4,49 µs | 4,51 µs | +0,5 % |

Medido con `Schema::attach` ya en vigor: la comprobación de la tabla adjunta
se hace una vez por sentencia y no se nota en el `get`. Las cifras del scan
varían unos puntos entre pasadas, sobre todo por el lado de la API directa:
scan + `filter` dio +20,7 % en una pasada y +15,7 % en otra, con `ojime` en
157 y 148 ns.

Lectura:

- **Escritura y `get`: entre +2 y +6 %.** Es el coste de codificar la fila
  desde `Value` y de comprobar los parámetros.
- **El byte de más por fila no lo pone la capa, sino la codificación.**
  `client_ip` va en varint, y una IP ocupa casi siempre 5 bytes en lugar de 4.
  Con un índice, `ojime` ocupa menos que la versión a mano, porque su entrada de
  índice no lleva valor.
- **El scan cuesta entre un 11 y un 16 % más.** De esa diferencia, en torno a
  un 9 % es el propio recorrido: el resultado del cursor pasa a una `Row` y el
  iterador se la entrega a quien llama. El resto es decodificar la columna,
  que la versión a mano lee en un desplazamiento fijo. La mayor parte del
  tiempo de un scan se va en el núcleo: `PageRef::parse`, `crc32` y
  `Pager::read` vuelven a ejecutarse en cada `Cursor::next`. Ese es el sitio
  donde mejorar, y la mejora alcanzaría a la API directa y a `ojime` por igual.
- **El +47 % de la poda viene de la forma del árbol, no de la capa.** Con el
  mismo `delete_range` a mano sobre una copia de las filas de `ojime`, escrita en
  el mismo orden y por lotes iguales, la diferencia baja a +4 %. Ya no se
  mide sobre el propio fichero de `ojime`, porque ese rechaza la escritura cruda.
- **`prepare` cuesta 1,2 µs.** Se hace una vez por sentencia, nunca en cada
  ejecución.
