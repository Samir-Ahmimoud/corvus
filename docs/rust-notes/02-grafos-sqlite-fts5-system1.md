# Apuntes de Rust 02: Grafos (`petgraph`), SQLite + FTS5, Aislamiento y Machine Learning (`System-One`)

> **Objetivo**: entender los conceptos clave de Rust y algoritmos que dan vida al **Hito 2** de **`corvus`** en [`crates/corvus-graph/`](../../crates/corvus-graph/Cargo.toml) y [`crates/corvus-system1/`](../../crates/corvus-system1/Cargo.toml): por qué `petgraph` usa índices `NodeIndex` en vez de punteros circulares, cómo funciona la búsqueda híbrida SQLite FTS5 + *Personalized PageRank*, cómo se aíslan los proyectos con `MemoryScope` y sanitización, cómo entrena un clasificador calibrado en Rust puro (`FNV-1a` + `softmax` + `SGD` + *Brier Score*), y por qué `f32::NAN` explica las diferencias entre `PartialEq` y `Eq` en `corvus-core`.

*(Si aún no has leído los apuntes anteriores, repasa [`00-workspace-y-fundamentos.md`](./00-workspace-y-fundamentos.md) y [`01-ownership-sandbox-async.md`](./01-ownership-sandbox-async.md).)*

---

## 1. Grafos en Rust con `petgraph` (`corvus-graph`)

En [`Cargo.toml`](../../Cargo.toml) y [`crates/corvus-graph/Cargo.toml`](../../crates/corvus-graph/Cargo.toml) aparece la dependencia:

```toml
petgraph = "0.7"
```

Para entender por qué `petgraph` está diseñado como está, primero hay que entender por qué los grafos son uno de los ejercicios clásicos donde los principiantes chocan con el *borrow checker* de Rust.

### 1.1. Por qué NO usamos punteros mutables circulares en Rust

En Python, JavaScript o C++, un nodo de grafo suele guardar referencias directas a sus vecinos:

```python
# En Python: ciclos y múltiples referencias mutables sin restricciones
nodo_a.vecinos.append(nodo_b)
nodo_b.vecinos.append(nodo_a)  # Ciclo A <-> B
```

Si intentas traducir ese diseño literalmente a Rust con referencias normales (`&mut Nodo`) o propiedad directa:

1. **Un valor solo tiene un dueño (*owner*)**: si `NodoA` es dueño de `NodoB` y `NodoB` es dueño de `NodoA`, ninguno puede existir antes que el otro ni destruirse de forma limpia.
2. **Ciclos con `Rc<RefCell<Nodo>>`**: aunque podrías envolver cada nodo en contadores de referencia con mutabilidad interior, aparecen tres problemas graves en `corvus`:
   - Si `A` apunta a `B` y `B` apunta a `A`, el contador de referencias nunca llega a `0` (**fuga de memoria**).
   - `RefCell` comprueba las reglas de préstamo en tiempo de ejecución y hace `panic!` si modificas un nodo mientras recorres otro enlace.
   - `Rc` **no es `Send + Sync`**: no puede compartirse entre tareas de `tokio`, mientras que nuestro trait [`MemoryGraph`](../../crates/corvus-core/src/traits.rs) exige `MemoryGraph: Send + Sync`.

### 1.2. `DiGraph<N, E>` y los índices `NodeIndex`

La solución idiomática en Rust es el patrón **Arena + Índices**, que `petgraph` implementa en **`DiGraph<N, E>`** (*Directed Graph*, grafo dirigido):

- **`N`** es el tipo de dato que vive dentro de cada **nodo** (por ejemplo, metadatos en RAM de un recuerdo: `node_id`, `MemoryScope`, `GraphView`, `MemoryStatus`, puntuación base).
- **`E`** es el tipo de dato que vive dentro de cada **arista dirigida** (por ejemplo, `EdgeRelation` de [`crates/corvus-core/src/types.rs`](../../crates/corvus-core/src/types.rs): `Causes`, `Invalidates`, `Supersedes`, `Prefers`, `UsesSkill`, `RelatesTo`, `DerivedFrom`, `Contradicts`, junto con un peso `f32`).

Por dentro, `DiGraph<N, E>` es el **único dueño** de dos vectores contiguos en memoria (`Vec`): uno para todos los nodos y otro para todas las aristas. Cuando añades un nodo con `grafo.add_node(datos)`, `petgraph` lo guarda en su `Vec` interno y te devuelve un identificador numérico ligero llamado **`NodeIndex`** (por defecto envuelve un `u32`).

```rust
use std::collections::HashMap;
use corvus_core::{EdgeRelation, GraphView, MemoryScope, ProjectId};
use petgraph::graph::{DiGraph, NodeIndex};

/// Datos ligeros que mantenemos en RAM por cada nodo del Context Graph.
#[derive(Debug, Clone)]
struct NodoGrafo {
    id: String,
    scope: MemoryScope,
    view: GraphView,
}

/// Información dirigida entre dos nodos (qué relación los une y con qué fuerza).
#[derive(Debug, Clone, Copy)]
struct AristaGrafo {
    relation: EdgeRelation,
    peso: f32,
}

fn construir_subgrafo_ejemplo(project_id: ProjectId) {
    // El DiGraph es el único dueño de todos los nodos y aristas.
    let mut grafo: DiGraph<NodoGrafo, AristaGrafo> = DiGraph::new();
    let mut indice_por_id: HashMap<String, NodeIndex> = HashMap::new();

    // add_node devuelve un NodeIndex (un entero Copy, sin lifetimes ni &mut).
    let idx_error = grafo.add_node(NodoGrafo {
        id: "mem-001".to_string(),
        scope: MemoryScope::Project(project_id),
        view: GraphView::Causal,
    });
    indice_por_id.insert("mem-001".to_string(), idx_error);

    let idx_regla = grafo.add_node(NodoGrafo {
        id: "mem-002".to_string(),
        scope: MemoryScope::Project(project_id),
        view: GraphView::Causal,
    });
    indice_por_id.insert("mem-002".to_string(), idx_regla);

    // Conectar nodos usando sus índices: no hay ciclos de ownership ni punteros colgantes.
    grafo.add_edge(
        idx_error,
        idx_regla,
        AristaGrafo {
            relation: EdgeRelation::Causes,
            peso: 1.0,
        },
    );

    // Podemos crear incluso una arista de vuelta sin molestar al borrow checker.
    grafo.add_edge(
        idx_regla,
        idx_error,
        AristaGrafo {
            relation: EdgeRelation::DerivedFrom,
            peso: 0.7,
        },
    );
}
```

**Ventajas clave de `NodeIndex`:**
1. **`NodeIndex` implementa `Copy`**: copiar un `NodeIndex` cuesta lo mismo que copiar un `u32` (4 bytes). No mantiene ningún préstamo vivo sobre el grafo.
2. **Apto para `tokio`**: un `DiGraph<NodoGrafo, AristaGrafo>` es `Send + Sync` automáticamente si `NodoGrafo` y `AristaGrafo` lo son, así que puede vivir detrás de `Arc<RwLock<...>>` dentro de `corvus-graph`.
3. **Acceso $O(1)$ en arrays planos**: en algoritmos iterativos, `idx.index()` te da un `usize` directo para indexar un `Vec<f32>` de puntuaciones sin buscar en tablas hash en cada paso.

> **Nota práctica sobre borrados en `DiGraph`**: si llamas a `grafo.remove_node(idx)` en `petgraph::graph::DiGraph`, el último nodo del vector se mueve al hueco vacío (*swap-remove*), cambiando su `NodeIndex`. Por eso, en el Context Graph Temporal de `corvus` preferimos **no borrar nodos** (usamos `MemoryStatus::Superseded` o `Rejected` y `valid_to: Some(...)` como en [`types.rs`](../../crates/corvus-core/src/types.rs) y [`traits.rs`](../../crates/corvus-core/src/traits.rs)), o bien reconstruimos el índice en memoria desde SQLite si ocurre una compactación.

### 1.3. *Personalized PageRank* (PPR) para búsqueda multi-salto

La búsqueda textual simple (como `LIKE` o incluso BM25 aislado) solo encuentra nodos que contienen literalmente las palabras de la consulta. En cambio, en el **Context Graph** (Decisiones **D-02** y **D-10** en [`DECISIONS.md`](../DECISIONS.md)), el conocimiento relevante suele estar a **2 o 3 saltos** de distancia:

```mermaid
flowchart LR
    Q["MemoryQuery (project_id, query, views)"] --> S["Sanitizador FTS5"]
    S --> SQL["SQLite FTS5 + Filtro MemoryScope y Temporal"]
    SQL -->|"Semillas (BM25)"| PPR["petgraph DiGraph + Personalized PageRank"]
    PPR -->|"Multi-salto (1..N saltos)"| Merge["Fusion hibrida y ordenacion total_cmp"]
    Merge --> Out["Vec MemoryNodeSummary (short_summary o body)"]
```

Por ejemplo: buscas *"fallo de permisos en sandbox"*, FTS5 encuentra el nodo episódico *"Error al montar .git en bwrap"*, y el grafo lo conecta mediante `EdgeRelation::Causes` con una regla procedimental *"Usar worktree aislado sin .git padre"* que ni siquiera repetía la palabra *"bwrap"*.

**¿Cómo funciona *Personalized PageRank* (PPR)?**

Imagina un caminante aleatorio que recorre el grafo empezando desde los nodos **semilla** (*seeds*) encontrados por SQLite FTS5:
- Sea $s \in \mathbb{R}^N$ el vector de semillas normalizado ($\sum_i s_i = 1$), proporcional a la relevancia inicial de cada nodo encontrado por FTS5.
- En cada iteración, fijamos un factor de amortiguamiento $\alpha$ (por ejemplo, `0.85`):
  - Con probabilidad **$1 - \alpha$ (`0.15`)**, el caminante **se teletransporta** de vuelta a las semillas $s$ (por eso es *Personalized* PageRank: la puntuación no mide importancia global de todo el grafo como en Google clásico, sino relevancia **centrada en tu consulta actual**).
  - Con probabilidad **$\alpha$ (`0.85`)**, sigue una arista saliente del nodo actual $u \to v$ proporcionalmente al peso de la arista $w(u, v)$.
  - Si un nodo no tiene aristas salientes (*dangling node*), su masa de probabilidad no se pierde: se redistribuye también hacia $s$ multiplicada por $\alpha$.

La ecuación de actualización en cada paso $t \to t+1$ es:

$$r^{(t+1)}(v) = (1 - \alpha) \cdot s(v) + \alpha \cdot \text{masa\_colgante}^{(t)} \cdot s(v) + \alpha \sum_{u \to v} \frac{w(u, v)}{\sum_{v'} w(u, v')} r^{(t)}(u)$$

Así se implementa de forma limpia y rápida en Rust sobre `petgraph::DiGraph`:

```rust
use petgraph::graph::{DiGraph, NodeIndex};
use petgraph::visit::EdgeRef;

/// Calcula Personalized PageRank sobre un DiGraph usando un vector de semillas.
/// Devuelve un Vec<f32> alineado con `idx.index()` cuya suma total es ~1.0.
fn personalized_pagerank(
    grafo: &DiGraph<NodoGrafo, AristaGrafo>,
    semillas: &[(NodeIndex, f32)],
    damping: f32,
    iteraciones: usize,
) -> Vec<f32> {
    let n = grafo.node_count();
    if n == 0 || semillas.is_empty() {
        return vec![0.0; n];
    }

    // 1. Construir y normalizar el vector de personalización `s` (suma = 1.0).
    let mut s = vec![0.0_f32; n];
    let mut suma_semillas = 0.0_f32;
    for &(idx, peso) in semillas {
        if peso > 0.0 && idx.index() < n {
            s[idx.index()] += peso;
            suma_semillas += peso;
        }
    }
    if suma_semillas <= f32::EPSILON {
        return vec![0.0; n];
    }
    for val in &mut s {
        *val /= suma_semillas;
    }

    // 2. Arrancar la distribución `rank` igual al vector de semillas.
    let mut rank = s.clone();

    for _ in 0..iteraciones {
        // Parte de teletransporte: (1 - alpha) * s
        let mut siguiente: Vec<f32> = s.iter().map(|&si| (1.0 - damping) * si).collect();
        let mut masa_colgante = 0.0_f32;

        for u_raw in 0..n {
            let r_u = rank[u_raw];
            if r_u <= 0.0 {
                continue;
            }
            let u = NodeIndex::new(u_raw);

            // Calculamos la suma de pesos salientes desde `u`.
            let peso_saliente_total: f32 = grafo
                .edges(u)
                .map(|arista| arista.weight().peso.max(0.0))
                .sum();

            if peso_saliente_total <= f32::EPSILON {
                // Nodo sin salidas: acumulamos su masa para devolverla a las semillas.
                masa_colgante += r_u;
            } else {
                for arista in grafo.edges(u) {
                    let w = arista.weight().peso.max(0.0);
                    if w > 0.0 {
                        let v_raw = arista.target().index();
                        siguiente[v_raw] += damping * r_u * (w / peso_saliente_total);
                    }
                }
            }
        }

        // Redistribuimos la masa de nodos sin salida hacia las semillas.
        if masa_colgante > 0.0 {
            for (i, &si) in s.iter().enumerate() {
                siguiente[i] += damping * masa_colgante * si;
            }
        }

        rank = siguiente;
    }

    rank
}
```

Fíjate en lo idiomático del código: **cero asignaciones de grafos temporales**, uso de iteradores (`.edges(u)`), y ejecución en microsegundos porque todo vive contiguo en memoria.

---

## 2. SQLite embebido + búsqueda full-text `FTS5` con `rusqlite`

Como documenta [`DECISIONS.md`](../DECISIONS.md) (**D-10**), `corvus` evita requerir servidores externos como Neo4j o Qdrant. En [`Cargo.toml`](../../Cargo.toml) tenemos:

```toml
rusqlite = { version = "0.32", features = ["bundled"] }
```

La feature `"bundled"` compila SQLite directamente dentro del binario de Rust (incluyendo la extensión **`FTS5`** activada por defecto). Además, siguiendo el patrón ya usado en `EventStore` dentro de [`crates/corvus-daemon/src/storage.rs`](../../crates/corvus-daemon/src/storage.rs), la conexión suele envolverse en `Arc<Mutex<Connection>>` con `PRAGMA journal_mode = WAL;` y ejecutarse dentro de `tokio::task::spawn_blocking` para no bloquear los hilos del runtime asíncrono `tokio`.

### 2.1. Qué es una tabla virtual `FTS5`

Una consulta SQL normal con `LIKE '%borrow checker%'` obliga a SQLite a leer fila por fila toda la tabla, no entiende relevancia ni ordena por frecuencia de términos.

Una tabla virtual **`FTS5`** (*Full-Text Search 5*) crea un **índice invertido**: para cada palabra tokenizada (por ejemplo `"borrow"`, `"checker"`), guarda la lista exacta de documentos y posiciones donde aparece, y calcula relevancia con el algoritmo **`bm25()`**:

```sql
-- Tabla relacional principal: fuente de verdad de nodos y su alcance/validez temporal
CREATE TABLE IF NOT EXISTS memory_nodes (
    id TEXT PRIMARY KEY,
    scope_kind TEXT NOT NULL,      -- 'project' o 'global'
    project_id TEXT,               -- NULL si scope_kind = 'global'
    view TEXT NOT NULL,            -- 'semantic', 'temporal', 'causal', 'entity'
    layer TEXT NOT NULL,           -- 'episodic', 'semantic', 'procedural'
    status TEXT NOT NULL,          -- 'active', 'candidate', 'superseded', 'rejected'
    title TEXT NOT NULL,
    short_summary TEXT NOT NULL,
    body TEXT NOT NULL,
    tags_text TEXT NOT NULL,
    valid_from TEXT NOT NULL,
    valid_to TEXT
);

-- Tabla virtual FTS5 para búsqueda textual rápida con ranking BM25.
-- `UNINDEXED` guarda el ID para hacer JOIN sin tokenizar guiones de UUIDs.
CREATE VIRTUAL TABLE IF NOT EXISTS memory_fts USING fts5(
    node_id UNINDEXED,
    title,
    short_summary,
    body,
    tags_text,
    tokenize = 'unicode61'
);
```

> **Detalle sutil de SQLite `bm25()`**: en FTS5, `bm25(memory_fts)` devuelve números **negativos** donde **más negativo significa mejor coincidencia** (por ejemplo, `-6.8` es más relevante que `-1.4`). En Rust solemos negarlo (`-bm25_raw`) y normalizarlo al rango `(0.0, 1.0]` antes de mezclarlo con el score de *Personalized PageRank*.

### 2.2. Por qué el sanitizado de queries `FTS5` es obligatorio

Un error muy común al empezar con `FTS5` es pasar el texto del usuario o del LLM directamente a `WHERE memory_fts MATCH ?1`.

Aunque usar parámetros (`params![query]`) te protege contra **inyección SQL**, **NO te protege contra errores de sintaxis propios del lenguaje de `FTS5`**. Para `FTS5`, ciertos caracteres y palabras son operadores sintácticos:

- `:` indica filtro de columna -> buscar `"std::io::Error"` falla con `no such column: std`.
- `-`, `+`, `*`, `^`, `(`, `)`, `"` son operadores -> buscar `"c++ / (algo)"` o `"foo-bar"` o comillas sin cerrar lanza `fts5: syntax error`.
- `AND`, `OR`, `NOT`, `NEAR` son operadores booleanos -> si un prompt dice `"why not"` o `"A AND"`, puede provocar un error sintáctico si queda mal formado.
- Una cadena vacía `""` en `MATCH ''` también produce error en `FTS5`.

La solución en Rust es **sanitizar la consulta** extrayendo únicamente tokens alfanuméricos válidos y envolviendo cada token entre comillas dobles para que `FTS5` lo trate siempre como literal seguro:

```rust
use rusqlite::{Connection, params};

/// Convierte una consulta libre en una expresión FTS5 segura,
/// evitando errores por `:`, `-`, `*`, paréntesis o palabras reservadas.
/// Devuelve `None` si no queda ningún token buscable.
fn sanitizar_query_fts5(entrada: &str) -> Option<String> {
    let mut tokens_seguros: Vec<String> = Vec::new();
    let mut actual = String::new();

    for ch in entrada.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            actual.push(ch);
        } else if !actual.is_empty() {
            tokens_seguros.push(std::mem::take(&mut actual));
        }
    }
    if !actual.is_empty() {
        tokens_seguros.push(actual);
    }

    // Eliminamos duplicados preservando el orden y envolvemos cada palabra
    // en comillas dobles `"..."` para neutralizar AND/OR/NOT/NEAR si aparecen como texto.
    let mut vistos = std::collections::HashSet::new();
    let terminos: Vec<String> = tokens_seguros
        .into_iter()
        .map(|t| t.to_ascii_lowercase())
        .filter(|t| !t.is_empty() && vistos.insert(t.clone()))
        .map(|t| format!("\"{t}\""))
        .collect();

    if terminos.is_empty() {
        None
    } else {
        // Unimos con `OR` para tener buen recall y dejamos que BM25 + PPR ordenen los mejores.
        Some(terminos.join(" OR "))
    }
}

/// Busca semillas candidatas en SQLite FTS5 respetando aislamiento y estado activo.
fn buscar_semillas_fts5(
    conn: &Connection,
    project_id_str: &str,
    include_global: bool,
    query_libre: &str,
    limite: usize,
) -> rusqlite::Result<Vec<(String, f32)>> {
    let Some(match_expr) = sanitizar_query_fts5(query_libre) else {
        // Si la consulta solo tenía símbolos (p. ej. "---"), no llamamos a MATCH ''
        return Ok(Vec::new());
    };

    let sql = "
        SELECT n.id, -bm25(memory_fts) AS relevancia
        FROM memory_fts
        JOIN memory_nodes n ON n.id = memory_fts.node_id
        WHERE memory_fts MATCH ?1
          AND n.status = 'active'
          AND n.valid_to IS NULL
          AND (
              (n.scope_kind = 'project' AND n.project_id = ?2)
              OR (?3 = 1 AND n.scope_kind = 'global')
          )
        ORDER BY bm25(memory_fts) ASC
        LIMIT ?4
    ";

    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(
        params![
            match_expr,
            project_id_str,
            i64::from(include_global),
            limite as i64
        ],
        |row| {
            let id: String = row.get(0)?;
            let relevancia: f64 = row.get(1)?;
            Ok((id, (relevancia.max(0.0) as f32)))
        },
    )?;

    rows.collect()
}
```

### 2.3. Cómo se combinan SQLite + FTS5 y `petgraph`

En **`corvus-graph`**, cada pieza hace lo que mejor sabe hacer:

| Componente | Responsabilidad en Hito 2 |
| :--- | :--- |
| **SQLite (`rusqlite`)** | Persistencia durable en disco (`corvusd.db`), transacciones ACID, filtrado temporal (`valid_from`, `valid_to`), filtrado estricto de `MemoryScope` y búsqueda léxica rápida con `FTS5` + `bm25`. |
| **`petgraph::DiGraph`** | Grafo dirigido en RAM con nodos y aristas (`EdgeRelation`) para propagar relevancia a **múltiples saltos** mediante *Personalized PageRank*. |
| **Fusión híbrida (`MemoryGraph::retrieve`)** | Toma las semillas `FTS5` (normalizadas), ejecuta `PPR` en el subgrafo permitido para el `ProjectId` y vistas `GraphView` solicitadas, combina `score_final = w_fts * score_fts + w_ppr * score_ppr`, y devuelve `Vec<MemoryNodeSummary>` (omitiendo `body: None` cuando `CapabilityProfile::summary_only_memory()` es `true`, protegiendo así la ventana de 8K tokens de `gemma4:e4b-it-qat`). |

---

## 3. Aislamiento en 2 capas y sanitización (`Project` vs `Global`)

El aprendizaje multi-proyecto (**D-04** y **D-12** en [`DECISIONS.md`](../DECISIONS.md)) plantea un dilema real:
- Si mezclas toda la memoria de todos tus repositorios en un único grafo, un prompt en tu proyecto open-source **Proyecto B** podría recuperar URLs internas, fragmentos propietarios o credenciales redactadas parcialmente del **Proyecto A** (*contaminación cruzada*).
- Si aíslas los proyectos por completo sin capa global, el agente olvida convenciones útiles de Rust o preferencias tuyas cada vez que abres un repo nuevo.

### 3.1. El contrato `MemoryScope` en `corvus-core`

En [`crates/corvus-core/src/traits.rs`](../../crates/corvus-core/src/traits.rs) el sistema de tipos modela explícitamente esas **2 capas aisladas**:

```rust
/// Dos capas aisladas de memoria (D-12, Hito 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Project(ProjectId),
    Global,
}
```

Y cada consulta (`MemoryQuery`) fija el contexto del proyecto solicitante y si permite consultar la capa global:

```rust
pub struct MemoryQuery {
    pub project_id: ProjectId,
    pub query: String,
    pub views: Vec<GraphView>,
    pub max_nodes: usize,
    pub include_global: bool,
}
```

Fíjate en `ProjectId` en [`crates/corvus-core/src/types.rs`](../../crates/corvus-core/src/types.rs): `ProjectId::from_repo_path(repo_path)` deriva un `Uuid` determinista a partir de la ruta canónica del repositorio usando `fnv1a_64`. Eso significa que Proyecto A y Proyecto B tienen `ProjectId` distintos, y gracias al `match` exhaustivo de Rust es trivial validar visibilidad tanto en SQL como en los recorridos del `DiGraph` de `petgraph`:

```rust
use corvus_core::{MemoryQuery, MemoryScope};

/// Regla de aislamiento en 2 capas: un nodo de otro proyecto JAMÁS es visible.
fn nodo_visible_para_consulta(scope_nodo: MemoryScope, query: &MemoryQuery) -> bool {
    match scope_nodo {
        MemoryScope::Project(pid) => pid == query.project_id,
        MemoryScope::Global => query.include_global,
    }
}
```

Observa la garantía en el recorrido de `petgraph`: aunque cargaras todos los nodos en un mismo almacén o en grafos separados, **ninguna arista ni paso de PPR cruza hacia un nodo con `MemoryScope::Project(otro)`**.

### 3.2. Promoción sanitizada + Inbox humano (`InboxProposal`)

¿Cómo pasa entonces un aprendizaje valioso del **Proyecto A** hacia **`MemoryScope::Global`** sin filtrar datos sensibles?

Nunca de forma silenciosa ni directa. Sigue un flujo de dos barreras (Reflejado en `InboxProposalKind::PromoteToGlobal` e `InboxProposal` en [`crates/corvus-core/src/types.rs`](../../crates/corvus-core/src/types.rs)):

```mermaid
flowchart TD
    ProjA["MemoryScope Project(A) - secretos y rutas privadas"] -->|"MemoryQuery con project_id A"| ResA["Resultados Proyecto A + Global"]
    ProjB["MemoryScope Project(B) - otro repositorio"] -->|"MemoryQuery con project_id B"| ResB["Resultados Proyecto B + Global"]
    ProjA -.->|"Aislamiento estricto - nunca cruza"| ProjB
    ProjA -->|"Sanitizador (redacta secretos, rutas, IPs)"| Inbox["InboxProposal PromoteToGlobal"]
    Inbox -->|"Aprobacion humana 1 tecla"| Global["MemoryScope Global (patrones abstractos)"]
    Global -->|"Si include_global es true"| ResA
    Global -->|"Si include_global es true"| ResB
```

1. **Sanitizador determinista en Rust**: antes de crear una `InboxProposal`, transforma el texto eliminando:
   - **Secretos y tokens** (por ejemplo prefijos `ghp_`, `github_pat_`, `sk-`, `AKIA`, cabeceras `Bearer ...`, credenciales en URLs `://usuario:clave@`) -> `[REDACTED_SECRET]`.
   - **Rutas locales privadas** (`/home/<usuario>/...`, `/Users/<usuario>/...`, rutas internas `.corvus-worktrees/...`) -> `<HOME>/...` o `<REPO>/...`.
   - **Identificadores de red/PII** (IPs privadas `10.x.x.x`, `192.168.x.x`, correos electrónicos) -> `[REDACTED_IP]` / `[REDACTED_EMAIL]`.
2. **Aprobación explícita en el Inbox**: `InboxProposal` almacena `sanitized_summary` y `sanitized_body` (no el texto crudo peligroso) con `status: InboxProposalStatus::Pending`. Solo cuando el usuario aprueba (`IpcRequest::InboxDecide { proposal_id, approve: true, .. }` en [`ipc.rs`](../../crates/corvus-core/src/ipc.rs)), el nodo sanitizado se promueve como copia independiente en `MemoryScope::Global`.

```rust
/// Ejemplo simplificado de sanitización previa a crear una InboxProposal global.
fn sanitizar_para_global(texto: &str) -> String {
    let mut salida = Vec::new();

    for palabra in texto.split_whitespace() {
        let limpia = if palabra.starts_with("ghp_")
            || palabra.starts_with("github_pat_")
            || palabra.starts_with("sk-")
            || palabra.starts_with("AKIA")
        {
            "[REDACTED_SECRET]".to_string()
        } else if palabra.starts_with("/home/") || palabra.starts_with("/Users/") {
            // Reemplaza /home/usuario/repo/... por <HOME>/...
            let partes: Vec<&str> = palabra.split('/').collect();
            if partes.len() > 3 {
                format!("<HOME>/{}", partes[3..].join("/"))
            } else {
                "<HOME>".to_string()
            }
        } else if palabra.contains('@') && palabra.contains('.') && !palabra.starts_with('@') {
            "[REDACTED_EMAIL]".to_string()
        } else {
            palabra.to_string()
        };
        salida.push(limpia);
    }

    salida.join(" ")
}
```

---

## 4. Machine Learning calibrado 100% en Rust puro (`corvus-system1`)

Si miras [`crates/corvus-system1/Cargo.toml`](../../crates/corvus-system1/Cargo.toml), verás algo llamativo: **no depende de Python, PyTorch, TensorFlow, ONNX ni CUDA**. Solo usa `corvus-core`, `rusqlite`, `serde`, `chrono`, `uuid`, `thiserror`, `tracing`, `tokio` y `async-trait`.

¿Por qué? Porque el contrato [`DecisionPlane`](../../crates/corvus-core/src/traits.rs) (**D-11**) está diseñado para decisiones estructuradas de control (*System-One*), no para generar texto libre:

```rust
pub struct TypedDecisionQuery {
    pub state_summary: String,
    pub question: String,
    pub choices: Vec<String>,
}

pub struct CalibratedChoice {
    pub choice_index: usize,
    pub choice: String,
    pub confidence: f32,
}
```

Necesitamos un modelo que responda en **microsegundos**, ocupe kilobytes en disco, no compita por VRAM con Ollama (`gemma4:e4b-it-qat`), aprenda al instante con cada pulsación en el Inbox TUI (**D-13**) y produzca **probabilidades calibradas**. Veamos las cuatro piezas matemáticas y su implementación en Rust puro.

### 4.1. *Feature Hashing* con `FNV-1a`

En aprendizaje automático clásico sobre texto (*Bag-of-Words* o *n-grams*), normalmente mantienes un diccionario `vocabulario: HashMap<String, usize>` que asigna un número a cada palabra nueva. Eso complica el entrenamiento incremental (*online learning*), porque el tamaño del vector crece cada vez que aparece una palabra nueva.

El truco del **Feature Hashing** (*Hashing Trick*) evita mantener diccionario:
1. Tomas un vector de pesos **de tamaño fijo** $D$ (por ejemplo, `D = 2048` cubetas en un `Vec<f32>`).
2. Para cada característica textual (por ejemplo `"q:sandbox"`, `"s:allowlist"`, `"c:pedir_confirmacion"`, o pares cruzados pregunta-opción `"qc:sandbox|pedir_confirmacion"`), calculas su hash de 64 bits con **FNV-1a**.
3. Calculas la cubeta destino como `indice = (hash as usize) % D`.
4. (Opcional recomendado) Usas otro bit del hash para elegir el signo `+1.0` o `-1.0` (*signed feature hashing*), de modo que si dos palabras raras colisionan en la misma cubeta, en promedio se cancelan en vez de sumar sesgo positivo.

Curiosidad real del repositorio: `corvus-core` ya implementa exactamente **FNV-1a de 64 bits** en [`crates/corvus-core/src/types.rs`](../../crates/corvus-core/src/types.rs) (líneas 37–44) para derivar `ProjectId`:

```rust
fn fnv1a_64(bytes: &[u8], seed: u64) -> u64 {
    let mut hash = seed;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}
```

> **Detalle de Rust en esa función**: fíjate en **`wrapping_mul`**. En modo *debug*, multiplicar enteros `u64` con `*` si hay desbordamiento (*overflow*) provoca un `panic!`. Como los algoritmos de hash dependen explícitamente de la aritmética modular de 64 bits, Rust ofrece `.wrapping_mul(...)` para expresar esa intención sin pánicos ni `unsafe`.

### 4.2. Puntuación lineal y `softmax` (de *logits* a probabilidades)

Dado un `TypedDecisionQuery`, `choices` puede tener 2, 3 o $K$ opciones distintas según la pregunta. En lugar de atar el modelo a un número fijo de clases, evaluamos cada opción candidata $c_k$ emparejándola con el estado y la pregunta:

1. Extraemos el vector disperso normalizado $\phi(\text{state}, \text{question}, c_k) \in \mathbb{R}^D$ mediante *Feature Hashing*.
2. Calculamos su puntuación bruta (*logit*) con el vector único de pesos $w \in \mathbb{R}^D$ y sesgo $b$:
   $$z_k = \sum_{(i, v_i) \in \phi_k} w_i \cdot v_i + b$$
3. Convertimos el vector de logits $[z_0, z_1, \dots, z_{K-1}]$ en probabilidades con **`softmax`**:
   $$p_k = \frac{e^{z_k - m}}{\sum_{j=0}^{K-1} e^{z_j - m}}, \quad \text{donde } m = \max_j z_j$$

**Por qué restamos `m = max_logit` (estabilidad numérica en `f32`)**:
En `f32`, `89.0_f32.exp()` ya supera `f32::MAX` y devuelve `f32::INFINITY`. Si dos opciones tuvieran logits `[95.0, 96.0]`, calcular `exp(z)` directamente produciría `inf / inf = f32::NAN`. Al restar el máximo `m`, el exponente mayor es siempre `0.0` (`exp(0.0) = 1.0`) y todos los demás son negativos (`exp(...)` en `(0.0, 1.0]`), evitando por completo desbordamientos y `NaN`.

### 4.3. Entrenamiento incremental con *SGD* (*Stochastic Gradient Descent*)

Cada vez que el usuario decide sobre una propuesta en el Inbox (`InboxDecide`) o corregimos una decisión, obtenemos un ejemplo etiquetado `(query, indice_correcto)`.

El entrenamiento con **SGD** optimiza la pérdida de entropía cruzada (*Cross-Entropy Loss*, $\mathcal{L} = -\ln p_y$):
- Si la clase correcta es $y$, el gradiente de la pérdida respecto a cada logit $z_k$ tiene una forma sorprendentemente sencilla:
  $$\frac{\partial \mathcal{L}}{\partial z_k} = p_k - \mathbb{1}[k = y]$$
- Es decir:
  - Para la opción correcta ($k = y$), el error es $p_y - 1 \le 0$: el paso de SGD **sube** el peso de las características asociadas a la opción correcta.
  - Para las opciones incorrectas ($k \neq y$), el error es $p_k \ge 0$: el paso de SGD **baja** el peso de las características que empujaron a esas opciones equivocadas.
- Añadimos decaimiento de pesos L2 (`weight_decay`, $\lambda$) para que ningún peso crezca sin control y las probabilidades no se vuelvan artificialmente extremas (`0.9999`).

### 4.4. Por qué medimos calibración con *Brier Score*

Mira los campos de `SystemOneMetrics` en [`crates/corvus-core/src/types.rs`](../../crates/corvus-core/src/types.rs):

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SystemOneMetrics {
    pub total_decisions: usize,
    pub labeled_examples: usize,
    pub accuracy: f32,
    pub brier_score: f32,
    pub model_version: u64,
    pub last_trained_at: Option<DateTime<Utc>>,
}
```

¿Por qué no basta con medir `accuracy` (porcentaje de aciertos)?
Imagina un clasificador que decide si un comando del agente es seguro o debe pedir confirmación al humano en el Inbox:
- Si acierta el 85% de las veces (`accuracy = 0.85`), pero en el 15% que falla afirma estar seguro al **`99%`** (`confidence = 0.99`), es **peligroso**: un umbral de confianza automática confiaría en él cuando está equivocado.
- Un modelo **bien calibrado** es aquel que, cuando predice `confidence = 0.70`, acierta aproximadamente el `70%` de esas veces; y cuando duda, reporta `0.50` para que `corvus` envíe la decisión al humano.

El **Brier Score** mide exactamente esa calibración comparando las probabilidades predichas contra el resultado real one-hot $y_{i,k} \in \{0, 1\}$:

$$\text{Brier}_{\text{multiclase}} = \frac{1}{N} \sum_{i=1}^{N} \sum_{k=0}^{K-1} (p_{i,k} - y_{i,k})^2$$

*(En su variante binaria de una sola probabilidad $p_i \in [0, 1]$, suele escribirse simplemente $(p_i - y_i)^2 \in [0, 1]$, donde adivinar `0.5` da `0.25`; en la suma multiclase sobre $K$ opciones, va de `0.0` perfecto a `2.0` peor posible, y adivinar `0.5` en 2 clases da `0.5`.)*

Lo fundamental en ambos casos:
- **`0.0` es calibración y acierto perfectos** (cuanto **menor**, mejor).
- Fallar diciendo `0.95` penaliza $(0.95 - 0)^2 = 0.9025$, casi el triple que fallar admitiendo duda con `0.55` ($(0.55 - 0)^2 = 0.3025$). Por eso se dice que es una *regla de puntuación propia*: obliga al modelo a ser honesto con su incertidumbre.

Aquí tienes un ejemplo completo, compacto y 100% Rust puro de estas cuatro piezas juntas:

```rust
const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0100_0000_01b3;

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Convierte un par (consulta, opción) en un vector disperso (índice, valor) normalizado L2.
fn feature_hash(consulta: &str, opcion: &str, dim: usize) -> Vec<(usize, f32)> {
    let mut sparse: Vec<(usize, f32)> = Vec::new();
    let opcion_norm = opcion.trim().to_ascii_lowercase();

    for token in consulta.split_whitespace() {
        let tok = token.trim().to_ascii_lowercase();
        if tok.is_empty() {
            continue;
        }
        // Característica cruzada pregunta-opción para que el modelo aprenda afinidad
        let clave = format!("qc:{tok}|{opcion_norm}");
        let h = fnv1a_64(clave.as_bytes());
        let bucket = (h as usize) % dim;
        // Bit alto del hash decide el signo (+1 o -1) para reducir sesgo de colisiones
        let signo = if (h >> 63) == 0 { 1.0_f32 } else { -1.0_f32 };
        sparse.push((bucket, signo));
    }

    // Normalización L2 para que consultas largas no disparen los logits
    let norma_cuadrada: f32 = sparse.iter().map(|&(_, v)| v * v).sum();
    let norma = norma_cuadrada.sqrt();
    if norma > f32::EPSILON {
        for (_, v) in &mut sparse {
            *v /= norma;
        }
    }
    sparse
}

/// Softmax numéricamente estable (resta el máximo para evitar overflow/NaN en f32).
fn softmax(logits: &[f32]) -> Vec<f32> {
    if logits.is_empty() {
        return Vec::new();
    }
    let max_logit = logits
        .iter()
        .copied()
        .fold(f32::NEG_INFINITY, f32::max);

    let exps: Vec<f32> = logits.iter().map(|&z| (z - max_logit).exp()).collect();
    let suma: f32 = exps.iter().sum();
    if suma <= f32::EPSILON {
        return vec![1.0 / logits.len() as f32; logits.len()];
    }
    exps.into_iter().map(|e| e / suma).collect()
}

/// Un paso incremental de SGD con regularización L2 sobre el vector de pesos `w`.
fn sgd_paso(
    pesos: &mut [f32],
    features_por_opcion: &[Vec<(usize, f32)>],
    probs: &[f32],
    indice_correcto: usize,
    learning_rate: f32,
    l2_decay: f32,
) {
    // 1. Regularización L2 (weight decay)
    let factor = (1.0 - learning_rate * l2_decay).max(0.0);
    for w in pesos.iter_mut() {
        *w *= factor;
    }

    // 2. Actualización por gradiente de Cross-Entropy: (p_k - y_k) * phi_k
    for (k, feats) in features_por_opcion.iter().enumerate() {
        let objetivo = if k == indice_correcto { 1.0_f32 } else { 0.0_f32 };
        let grad_logit = probs[k] - objetivo;
        for &(bucket, val) in feats {
            pesos[bucket] -= learning_rate * grad_logit * val;
        }
    }
}

/// Calcula el Brier Score multiclase sobre un ejemplo (0.0 = perfecto).
fn brier_ejemplo(probs: &[f32], indice_correcto: usize) -> f32 {
    probs
        .iter()
        .enumerate()
        .map(|(k, &p)| {
            let y = if k == indice_correcto { 1.0_f32 } else { 0.0_f32 };
            let diff = p - y;
            diff * diff
        })
        .sum()
}
```

---

## 5. `PartialEq` vs `Eq` en Rust (caso real del Hito 2)

Si abres [`crates/corvus-core/src/types.rs`](../../crates/corvus-core/src/types.rs), [`crates/corvus-core/src/traits.rs`](../../crates/corvus-core/src/traits.rs) y [`crates/corvus-core/src/ipc.rs`](../../crates/corvus-core/src/ipc.rs), notarás una diferencia muy específica en los `#[derive(...)]`: algunos tipos derivan `PartialEq, Eq`, mientras que otros **solo derivan `PartialEq`** (sin `Eq`).

### 5.1. Qué distingue a `PartialEq` de `Eq`

En la biblioteca estándar (`std::cmp`), Rust separa la igualdad en dos niveles:

1. **`PartialEq`**: habilita los operadores `==` y `!=`. Exige simetría ($a = b \implies b = a$) y transitividad ($a = b \land b = c \implies a = c$), **pero NO exige reflexividad** ($x == x$ puede ser `false`).
2. **`Eq`**: es un *trait marcador* (`pub trait Eq: PartialEq {}`) sin métodos nuevos. Que un tipo implemente `Eq` es una **promesa al compilador** de que la igualdad es una relación de equivalencia total, incluida la **reflexividad**: para todo valor $x$, `x == x` es **siempre `true`**.

### 5.2. El culpable: `f32::NAN != f32::NAN`

Según el estándar universal de punto flotante **IEEE 754**, los tipos `f32` y `f64` incluyen el valor especial `NaN` (*Not a Number*, por ejemplo `0.0_f32 / 0.0_f32`). Y según ese estándar:

```rust
let x = f32::NAN;
assert!(x != x); // ¡Cierto! En IEEE 754, NaN no es igual ni a sí mismo.
```

Como `f32` viola la reflexividad (`f32::NAN == f32::NAN` es `false`), **`f32` implementa `PartialEq`, pero NO implementa `Eq`**. Y en Rust, `#[derive(Eq)]` solo compila si **todos** los campos de la estructura implementan `Eq`.

### 5.3. Mapa real en `corvus-core` (Hito 2)

Veamos exactamente cómo afecta esto a los tipos reales del Hito 2:

| Tipo | Archivo | Campos con `f32` | ¿Deriva `PartialEq`? | ¿Deriva `Eq`? | Motivo exacto |
| :--- | :--- | :--- | :---: | :---: | :--- |
| **`MemoryNodeSummary`** | [`traits.rs`](../../crates/corvus-core/src/traits.rs) | `score: f32` | Sí | **No** | `score` es `f32` (puntuación híbrida FTS5 + PPR) |
| **`CalibratedChoice`** | [`traits.rs`](../../crates/corvus-core/src/traits.rs) | `confidence: f32` | Sí | **No** | `confidence` es `f32` (probabilidad `softmax`) |
| **`InboxProposal`** | [`types.rs`](../../crates/corvus-core/src/types.rs) | `confidence: f32` | Sí | **No** | `confidence` es `f32` |
| **`SystemOneMetrics`** | [`types.rs`](../../crates/corvus-core/src/types.rs) | `accuracy: f32`, `brier_score: f32` | Sí | **No** | Contiene dos `f32` |
| **`IpcPayload` e `IpcResponse`** | [`ipc.rs`](../../crates/corvus-core/src/ipc.rs) | *(indirectos)* | Sí | **No** | Variantes como `MemoryAdded`, `MemoryQueryResult`, `InboxProposals`, `InboxDecided` y `SystemOneMetrics` envuelven los structs anteriores |
| **`IpcRequest`** | [`ipc.rs`](../../crates/corvus-core/src/ipc.rs) | Ninguno | Sí | **Sí** | Sus variantes (`MemoryAdd`, `MemoryQuery`, `InboxDecide`, `SystemOneTrain`, etc.) solo llevan strings, enteros, rutas y enums |
| **`GraphStats` y `VaultSyncReport`** | [`types.rs`](../../crates/corvus-core/src/types.rs) | Ninguno | Sí | **Sí** | Solo contienen `usize` y `PathBuf` |
| **`AgentEvent` y `AgentEventEnvelope`** | [`types.rs`](../../crates/corvus-core/src/types.rs) | Ninguno | Sí | **Sí** | `AgentEvent::SystemOneTrained` usa **`accuracy_pct: u8`** en vez de `f32` |

Fíjate en la decisión de diseño dentro de [`crates/corvus-core/src/types.rs`](../../crates/corvus-core/src/types.rs):

```rust
    // En AgentEvent (líneas 528-531 de types.rs):
    SystemOneTrained {
        labeled_examples: usize,
        accuracy_pct: u8,
    },
```

¿Por qué **`accuracy_pct: u8`** (un entero de `0` a `100`) en vez de `accuracy: f32`?
1. Si `AgentEvent::SystemOneTrained` usara `f32`, ni `AgentEvent` ni `AgentEventEnvelope` podrían derivar `Eq`.
2. Para el **Event Log inmutable** de `corvusd`, mantener `Eq` garantiza igualdad exacta y determinista sin valores `NaN` ni problemas de redondeo flotante en JSON/SQLite (`0.8700000047683716` vs `0.87`).

### 5.4. Tres consecuencias prácticas al programar en Rust

1. **Los tests con `assert_eq!` siguen funcionando**: en [`crates/corvus-core/src/lib.rs`](../../crates/corvus-core/src/lib.rs), el test `hito2_enums_and_ipc_roundtrip_work` hace `assert_eq!(resp, resp_decoded);` sobre `IpcResponse` aunque `IpcResponse` no tenga `Eq`. Esto es porque la macro `assert_eq!` solo requiere `PartialEq + Debug`.
2. **No puedes usar tipos con `f32` como clave de `HashMap` / `HashSet`**: las tablas hash en Rust exigen `Eq + Hash` en las claves (si una clave `NaN` no fuera igual a sí misma, jamás podrías volver a recuperarla del `HashMap`). Por eso tipos clave como `ProjectId`, `SessionId`, `MemoryScope`, `GraphView` o `MemoryLayer` nunca contienen `f32` y sí derivan `Eq` y `Hash`.
3. **Ordenar un `Vec<MemoryNodeSummary>` por `score: f32`**: el método `.sort_by_key(...)` o `.sort()` exige `Ord` (que a su vez exige `Eq`), así que **no compilará** sobre un `f32`. La forma idiomática y segura en Rust moderno es usar **`f32::total_cmp`**, que define un orden total incluso si apareciera un `NaN`:

```rust
use corvus_core::MemoryNodeSummary;

fn ordenar_resultados_por_relevancia(nodos: &mut [MemoryNodeSummary]) {
    // Orden descendente: mayor `score` primero, sin pánicos ante NaN ni parcialidades.
    nodos.sort_by(|a, b| b.score.total_cmp(&a.score));
}
```

---

## Resumen rápido de referencia (Hito 2)

- **Grafos en RAM**: `petgraph::DiGraph<N, E>` posee nodos y aristas en vectores contiguos y usa `NodeIndex` (`Copy`) para evitar ciclos de referencias mutables con el *borrow checker*. **Personalized PageRank** propaga relevancia multi-salto desde semillas con un factor $\alpha$ de retorno a la consulta.
- **SQLite + `FTS5`**: `rusqlite` (`bundled`) provee índice invertido `FTS5` con `bm25()`. **Sanitizar la query** antes de `MATCH` evita errores sintácticos con `:`, `-`, `*`, comillas o palabras clave (`AND`/`OR`/`NOT`).
- **Aislamiento en 2 capas**: `MemoryScope::Project(ProjectId)` y `MemoryScope::Global` impiden fugas entre repositorios; la promoción a `Global` requiere **sanitización** (secretos, rutas, PII) + aprobación humana (`InboxProposalKind::PromoteToGlobal`).
- **System-One en Rust puro**: *Feature Hashing* con `fnv1a_64` (`wrapping_mul`) -> proyección lineal -> `softmax` estable (`- max_logit`) -> aprendizaje `SGD` incremental -> calibración medida con **Brier Score**.
- **`PartialEq` vs `Eq`**: `f32::NAN != f32::NAN` impide implementar `Eq` en `MemoryNodeSummary`, `InboxProposal`, `SystemOneMetrics`, `IpcPayload` e `IpcResponse`; mientras que `AgentEvent` conserva `Eq` usando `accuracy_pct: u8`, y para ordenar por `score: f32` usamos `f32::total_cmp`.
