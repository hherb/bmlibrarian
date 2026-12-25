"""
Paper Weight Database Operations

Functions for database persistence and caching of paper weight assessments:
- Caching: retrieve cached assessments by document_id and version
- Storage: store assessments with full audit trail
- Document retrieval: fetch documents from database
- Replication status: query replication information

Uses DatabaseManager for PostgreSQL connectivity (golden rule #5).
"""

import json
import logging
from typing import Iterable, Optional, Dict, List

from .extractors import DEFAULT_STUDY_TYPE_HIERARCHY
from .llm_assessors import MQ_COMPONENTS, ROB_COMPONENTS
from .models import (
    AssessmentDetail,
    DimensionScore,
    PaperWeightResult,
    DIMENSION_STUDY_DESIGN,
    DIMENSION_SAMPLE_SIZE,
    DIMENSION_METHODOLOGICAL_QUALITY,
    DIMENSION_RISK_OF_BIAS,
    DIMENSION_REPLICATION_STATUS,
)
from ...database import (
    DatabaseManager,
    get_db_manager,
    pmid_select_expr,
    pubmed_source_id,
)


logger = logging.getLogger(__name__)

# Replication scoring constants
# Score depends on number of replications and their quality relative to the original
REPLICATION_SCORE_SINGLE_COMPARABLE = 5.0   # One replication of comparable quality
REPLICATION_SCORE_SINGLE_HIGHER = 8.0       # One replication of higher quality
REPLICATION_SCORE_MULTIPLE_COMPARABLE = 8.0  # 2+ replications of comparable quality
REPLICATION_SCORE_MULTIPLE_HIGHER = 10.0     # 2+ replications of higher quality
REPLICATION_SCORE_LOWER_QUALITY = 3.0        # Lower quality replications

# Audit-trail markers of the placeholder scores stored before #349 when an
# assessment failed (neutral 5.0 / 0.0 instead of an error). Current code
# raises instead, so a cached row carrying one is a failure, not a result.
PLACEHOLDER_MARKER = 'error'  # dimension or component name of a failed assessment
PLACEHOLDER_VALUE = 'assessment_failed'
PLACEHOLDER_REASONING_PREFIXES = (
    'LLM assessment failed',
    'LLM extraction failed',
    'No document text available for LLM extraction',
)
# Study type a reply may give besides a hierarchy key; pre-#349 rows also hold
# off-hierarchy types ("cohort study"), which were scored a neutral 5.0
UNKNOWN_STUDY_TYPE = 'unknown'
# Pre-#349 MQ/RoB rows were written per reply key, so a malformed reply left a
# component set other than the one the prompt asks for
EXPECTED_COMPONENTS = {
    DIMENSION_METHODOLOGICAL_QUALITY: frozenset(MQ_COMPONENTS),
    DIMENSION_RISK_OF_BIAS: frozenset(ROB_COMPONENTS),
}
# Reasoning of MQ/RoB rows taken from a StudyAssessmentAgent result, exempt
# from EXPECTED_COMPONENTS: its MQ rows use their own component names, and it
# writes only the RoB components the study assessment rated
STUDY_ASSESSMENT_REASONING_PREFIXES = (
    'Extracted from StudyAssessmentAgent',
    'Estimated from StudyAssessmentAgent',
)


def get_cached_assessment(
    document_id: int,
    version: str,
    db_manager: Optional[DatabaseManager] = None,
    study_types: Optional[Iterable[str]] = None,
) -> Optional[PaperWeightResult]:
    """
    Retrieve cached assessment from database.

    Checks for existing assessment with matching document_id and assessor_version.

    Args:
        document_id: Database ID of document
        version: Assessor version to match
        db_manager: Database to use (default: the global manager)
        study_types: Study types of the configured hierarchy, valid in a
            cached row besides DEFAULT_STUDY_TYPE_HIERARCHY's

    Returns:
        PaperWeightResult if cached, None otherwise (also when the cached row
        holds a failed or malformed assessment's placeholder scores, see
        ``failure_placeholder_reason``, so the caller re-assesses and
        overwrites it)

    Raises:
        Exception: Database errors are logged and re-raised, so callers can
            tell a failure from an empty result.
    """
    try:
        db_manager = db_manager or get_db_manager()
        with db_manager.get_connection() as conn:
            with conn.cursor() as cur:
                # Fetch assessment
                cur.execute("""
                    SELECT
                        assessment_id,
                        document_id,
                        assessed_at,
                        assessor_version,
                        study_design_score,
                        sample_size_score,
                        methodological_quality_score,
                        risk_of_bias_score,
                        replication_status_score,
                        final_weight,
                        dimension_weights,
                        study_type,
                        sample_size
                    FROM paper_weights.assessments
                    WHERE document_id = %s AND assessor_version = %s
                """, (document_id, version))

                row = cur.fetchone()
                if not row:
                    return None

                assessment_id = row[0]

                # Fetch assessment details
                cur.execute("""
                    SELECT
                        dimension,
                        component,
                        extracted_value,
                        score_contribution,
                        evidence_text,
                        reasoning
                    FROM paper_weights.assessment_details
                    WHERE assessment_id = %s
                    ORDER BY detail_id
                """, (assessment_id,))

                details = cur.fetchall()

                reason = failure_placeholder_reason(details, study_types)
                if reason:
                    logger.warning(
                        f"Ignoring cached assessment {assessment_id} of document "
                        f"{document_id}: placeholder scores from a failed or "
                        f"malformed assessment ({reason}); re-assessing"
                    )
                    return None

                # Convert to PaperWeightResult
                return _reconstruct_result_from_db(row, details)

    except Exception as e:
        logger.error(f"Error fetching cached assessment: {e}", exc_info=True)
        raise


def is_failure_placeholder(detail_row: tuple) -> bool:
    """
    Whether a stored audit-trail row marks a failed assessment's placeholder.

    Args:
        detail_row: (dimension, component, extracted_value, score_contribution,
            evidence_text, reasoning) from paper_weights.assessment_details

    Returns:
        True if the row was written for a failure instead of a real score
    """
    dimension, component, extracted_value, _, _, reasoning = detail_row
    return (
        PLACEHOLDER_MARKER in (dimension, component)
        or extracted_value == PLACEHOLDER_VALUE
        or (reasoning or '').startswith(PLACEHOLDER_REASONING_PREFIXES)
    )


def failure_placeholder_reason(
    detail_rows: List[tuple],
    study_types: Optional[Iterable[str]] = None,
) -> Optional[str]:
    """
    Why a cached assessment's audit trail shows pre-#349 placeholder scores.

    Besides the failure markers of ``is_failure_placeholder``, catches the
    malformed replies that were scored without a marker: an off-hierarchy
    study type, no methodological-quality rows at all, and an LLM
    methodological-quality or risk-of-bias reply whose components differ
    from the ones the prompt asks for. Not caught, because they look like
    genuine answers (#357): a reply that lacked the ``study_type`` or
    ``sample_size`` key, one with every expected component but no ``score``
    (each counted 0.0), and an LLM risk-of-bias reply that wrote no rows.

    Args:
        detail_rows: (dimension, component, extracted_value,
            score_contribution, evidence_text, reasoning) rows of one
            assessment from paper_weights.assessment_details
        study_types: Study types of the configured hierarchy, valid besides
            DEFAULT_STUDY_TYPE_HIERARCHY's and 'unknown'

    Returns:
        The reason the assessment must be re-run instead of served from the
        cache, or None if it can be served
    """
    if any(is_failure_placeholder(row) for row in detail_rows):
        return 'a row marks a failed assessment'
    known_types = {*DEFAULT_STUDY_TYPE_HIERARCHY, *(study_types or ()), UNKNOWN_STUDY_TYPE}
    components: Dict[str, set] = {dimension: set() for dimension in EXPECTED_COMPONENTS}
    from_study_assessment = set()
    for dimension, component, extracted_value, _, _, reasoning in detail_rows:
        if (dimension == DIMENSION_STUDY_DESIGN and component == 'study_type'
                and extracted_value not in known_types):
            return f"study type {extracted_value!r} is not in the hierarchy"
        if dimension in components:
            components[dimension].add(component)
            if (reasoning or '').startswith(STUDY_ASSESSMENT_REASONING_PREFIXES):
                from_study_assessment.add(dimension)
    # Every writer stores MQ rows; a pre-#345 reply without dict values stored none
    if not components[DIMENSION_METHODOLOGICAL_QUALITY]:
        return 'it has no methodological quality rows'
    for dimension, found in components.items():
        # An empty RoB set is not flagged: a study assessment with no stated risks writes no rows
        if found and dimension not in from_study_assessment and found != EXPECTED_COMPONENTS[dimension]:
            return f"its {dimension} components {sorted(found)} differ from the prompt's"
    return None


def _reconstruct_result_from_db(
    assessment_row: tuple,
    detail_rows: List[tuple]
) -> PaperWeightResult:
    """
    Reconstruct PaperWeightResult from database rows.

    Args:
        assessment_row: Row from paper_weights.assessments
        detail_rows: Rows from paper_weights.assessment_details

    Returns:
        Reconstructed PaperWeightResult
    """
    # Unpack assessment row
    (assessment_id, document_id, assessed_at, assessor_version,
     study_design_score, sample_size_score, methodological_quality_score,
     risk_of_bias_score, replication_status_score, final_weight,
     dimension_weights, study_type, sample_size_n) = assessment_row

    # Parse dimension weights (JSONB)
    if isinstance(dimension_weights, str):
        dimension_weights = json.loads(dimension_weights)

    # Group details by dimension
    dimension_details: Dict[str, List[AssessmentDetail]] = {
        DIMENSION_STUDY_DESIGN: [],
        DIMENSION_SAMPLE_SIZE: [],
        DIMENSION_METHODOLOGICAL_QUALITY: [],
        DIMENSION_RISK_OF_BIAS: [],
        DIMENSION_REPLICATION_STATUS: []
    }

    for detail_row in detail_rows:
        (dimension, component, extracted_value, score_contribution,
         evidence_text, reasoning) = detail_row

        if dimension in dimension_details:
            dimension_details[dimension].append(AssessmentDetail(
                dimension=dimension,
                component=component,
                extracted_value=extracted_value,
                score_contribution=float(score_contribution) if score_contribution else 0.0,
                evidence_text=evidence_text,
                reasoning=reasoning
            ))

    # Create dimension scores
    study_design = DimensionScore(
        dimension_name=DIMENSION_STUDY_DESIGN,
        score=float(study_design_score),
        details=dimension_details[DIMENSION_STUDY_DESIGN]
    )

    sample_size_dim = DimensionScore(
        dimension_name=DIMENSION_SAMPLE_SIZE,
        score=float(sample_size_score),
        details=dimension_details[DIMENSION_SAMPLE_SIZE]
    )

    methodological_quality = DimensionScore(
        dimension_name=DIMENSION_METHODOLOGICAL_QUALITY,
        score=float(methodological_quality_score),
        details=dimension_details[DIMENSION_METHODOLOGICAL_QUALITY]
    )

    risk_of_bias = DimensionScore(
        dimension_name=DIMENSION_RISK_OF_BIAS,
        score=float(risk_of_bias_score),
        details=dimension_details[DIMENSION_RISK_OF_BIAS]
    )

    replication_status = DimensionScore(
        dimension_name=DIMENSION_REPLICATION_STATUS,
        score=float(replication_status_score),
        details=dimension_details[DIMENSION_REPLICATION_STATUS]
    )

    # Create result
    return PaperWeightResult(
        document_id=document_id,
        assessor_version=assessor_version,
        assessed_at=assessed_at,
        study_design=study_design,
        sample_size=sample_size_dim,
        methodological_quality=methodological_quality,
        risk_of_bias=risk_of_bias,
        replication_status=replication_status,
        final_weight=float(final_weight),
        dimension_weights=dimension_weights,
        study_type=study_type,
        sample_size_n=sample_size_n
    )


def store_assessment(
    result: PaperWeightResult,
    db_manager: Optional[DatabaseManager] = None,
) -> None:
    """
    Store assessment in database with full audit trail.

    Inserts into both paper_weights.assessments and paper_weights.assessment_details.
    Uses ON CONFLICT to handle re-assessments with same version.

    Args:
        result: PaperWeightResult to store
        db_manager: Database to use (default: the global manager)
    """
    try:
        db_manager = db_manager or get_db_manager()
        with db_manager.get_connection() as conn:
            with conn.cursor() as cur:
                # Insert/update assessment
                cur.execute("""
                    INSERT INTO paper_weights.assessments (
                        document_id,
                        assessor_version,
                        assessed_at,
                        study_design_score,
                        sample_size_score,
                        methodological_quality_score,
                        risk_of_bias_score,
                        replication_status_score,
                        final_weight,
                        dimension_weights,
                        study_type,
                        sample_size
                    ) VALUES (
                        %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s, %s
                    )
                    ON CONFLICT (document_id, assessor_version)
                    DO UPDATE SET
                        assessed_at = EXCLUDED.assessed_at,
                        study_design_score = EXCLUDED.study_design_score,
                        sample_size_score = EXCLUDED.sample_size_score,
                        methodological_quality_score = EXCLUDED.methodological_quality_score,
                        risk_of_bias_score = EXCLUDED.risk_of_bias_score,
                        replication_status_score = EXCLUDED.replication_status_score,
                        final_weight = EXCLUDED.final_weight,
                        dimension_weights = EXCLUDED.dimension_weights,
                        study_type = EXCLUDED.study_type,
                        sample_size = EXCLUDED.sample_size
                    RETURNING assessment_id
                """, (
                    result.document_id,
                    result.assessor_version,
                    result.assessed_at,
                    result.study_design.score,
                    result.sample_size.score,
                    result.methodological_quality.score,
                    result.risk_of_bias.score,
                    result.replication_status.score,
                    result.final_weight,
                    json.dumps(result.dimension_weights),
                    result.study_type,
                    result.sample_size_n
                ))

                assessment_id = cur.fetchone()[0]

                # Delete old details (if updating)
                cur.execute("""
                    DELETE FROM paper_weights.assessment_details
                    WHERE assessment_id = %s
                """, (assessment_id,))

                # Insert new details
                all_details = result.get_all_details()
                for detail in all_details:
                    cur.execute("""
                        INSERT INTO paper_weights.assessment_details (
                            assessment_id,
                            dimension,
                            component,
                            extracted_value,
                            score_contribution,
                            evidence_text,
                            reasoning
                        ) VALUES (%s, %s, %s, %s, %s, %s, %s)
                    """, (
                        assessment_id,
                        detail.dimension,
                        detail.component,
                        detail.extracted_value,
                        detail.score_contribution,
                        detail.evidence_text,
                        detail.reasoning
                    ))

                conn.commit()

    except Exception as e:
        logger.error(f"Error storing assessment: {e}", exc_info=True)
        raise


def get_document(
    document_id: int,
    db_manager: Optional[DatabaseManager] = None,
) -> dict:
    """
    Fetch document from database by ID.

    Args:
        document_id: Database ID of document
        db_manager: Database to use (default: the global manager)

    Returns:
        Document dict with title, abstract, and full_text fields

    Raises:
        ValueError: If document not found
    """
    try:
        db_manager = db_manager or get_db_manager()
        with db_manager.get_connection() as conn:
            with conn.cursor() as cur:
                cur.execute("""
                    SELECT
                        id,
                        title,
                        abstract,
                        full_text
                    FROM public.document
                    WHERE id = %s
                """, (document_id,))

                row = cur.fetchone()
                if not row:
                    raise ValueError(f"Document {document_id} not found")

                return {
                    'id': row[0],
                    'title': row[1],
                    'abstract': row[2],
                    'full_text': row[3]
                }

    except ValueError:
        raise
    except Exception as e:
        logger.error(f"Error fetching document {document_id}: {e}", exc_info=True)
        raise


def check_replication_status(
    document_id: int,
    db_manager: Optional[DatabaseManager] = None,
) -> DimensionScore:
    """
    Check replication status from database.

    Queries paper_weights.replications table for this document.
    Initially manual entry only - automated discovery is future work.

    Args:
        document_id: Database ID of document
        db_manager: Database to use (default: the global manager)

    Returns:
        DimensionScore for replication status

    Raises:
        Exception: Database errors are logged and re-raised, so callers can
            tell a failure from an empty result.
    """
    try:
        db_manager = db_manager or get_db_manager()
        with db_manager.get_connection() as conn:
            with conn.cursor() as cur:
                # Check for replications
                cur.execute("""
                    SELECT
                        replication_id,
                        replication_type,
                        quality_comparison,
                        confidence
                    FROM paper_weights.replications
                    WHERE source_document_id = %s
                    AND replication_type = 'confirms'
                """, (document_id,))

                replications = cur.fetchall()

                if not replications:
                    # No replications found
                    dimension_score = DimensionScore(
                        dimension_name=DIMENSION_REPLICATION_STATUS,
                        score=0.0
                    )
                    dimension_score.add_detail(
                        component='replication_count',
                        value='0',
                        contribution=0.0,
                        reasoning='No confirming replications found in database'
                    )
                    return dimension_score

                # Calculate score based on replications
                replication_count = len(replications)
                quality_comparison = replications[0][2]  # First replication quality

                # Scoring logic
                score = _calculate_replication_score(replication_count, quality_comparison)

                dimension_score = DimensionScore(
                    dimension_name=DIMENSION_REPLICATION_STATUS,
                    score=score
                )

                dimension_score.add_detail(
                    component='replication_count',
                    value=str(replication_count),
                    contribution=score,
                    reasoning=f'{replication_count} confirming replications found (quality: {quality_comparison})'
                )

                return dimension_score

    except Exception as e:
        logger.error(f"Error checking replication status: {e}", exc_info=True)
        raise


def _calculate_replication_score(replication_count: int, quality_comparison: str) -> float:
    """
    Calculate replication status score based on count and quality.

    Scoring rubric:
    - Single replication of comparable quality: 5.0
    - Single replication of higher quality: 8.0
    - Multiple (2+) replications of comparable quality: 8.0
    - Multiple (2+) replications of higher quality: 10.0
    - Lower quality replications: 3.0

    Args:
        replication_count: Number of confirming replications
        quality_comparison: Quality comparison ('higher', 'comparable', 'lower')

    Returns:
        Score (0-10)
    """
    if replication_count == 1 and quality_comparison == 'comparable':
        return REPLICATION_SCORE_SINGLE_COMPARABLE
    elif replication_count == 1 and quality_comparison == 'higher':
        return REPLICATION_SCORE_SINGLE_HIGHER
    elif replication_count >= 2 and quality_comparison == 'comparable':
        return REPLICATION_SCORE_MULTIPLE_COMPARABLE
    elif replication_count >= 2 and quality_comparison == 'higher':
        return REPLICATION_SCORE_MULTIPLE_HIGHER
    else:
        return REPLICATION_SCORE_LOWER_QUALITY


# Search and query limits
SEARCH_RESULT_LIMIT = 50
RECENT_ASSESSMENTS_LIMIT = 20
DEFAULT_SEMANTIC_THRESHOLD = 0.6


def semantic_search_documents(
    query: str,
    limit: int = SEARCH_RESULT_LIMIT,
    threshold: float = DEFAULT_SEMANTIC_THRESHOLD
) -> List[Dict]:
    """
    Search documents using semantic similarity (vector search).

    Uses the semantic_docsearch PostgreSQL function for fast embedding-based search.

    Args:
        query: Natural language query for semantic matching
        limit: Maximum number of results to return
        threshold: Similarity threshold (0.0 to 1.0, higher = more similar)

    Returns:
        List of document dictionaries with id, title, pmid, doi, year, similarity,
        has_pdf, has_full_text, pdf_filename. ``pmid`` is ``None`` for
        non-PubMed rows.

    Raises:
        Exception: Database errors are logged and re-raised, so callers can
            tell a failure from an empty result.
    """
    try:
        db_manager = get_db_manager()
        with db_manager.get_connection() as conn:
            with conn.cursor() as cur:
                cur.execute(f"""
                    SELECT
                        d.id,
                        d.title,
                        {pmid_select_expr('d')} as pmid,
                        d.doi,
                        EXTRACT(YEAR FROM d.publication_date)::INTEGER as year,
                        s.score as similarity,
                        d.pdf_filename IS NOT NULL AND d.pdf_filename != '' as has_pdf,
                        d.full_text IS NOT NULL AND d.full_text != '' as has_full_text,
                        d.pdf_filename,
                        d.pdf_url
                    FROM semantic_docsearch(%s, %s, %s) s
                    JOIN public.document d ON s.document_id = d.id
                    ORDER BY s.score DESC
                """, (pubmed_source_id(db_manager), query, threshold, limit))

                rows = cur.fetchall()
                return [
                    {
                        'id': row[0],
                        'title': row[1],
                        'pmid': row[2],
                        'doi': row[3],
                        'year': row[4],
                        'similarity': float(row[5]) if row[5] else None,
                        'has_pdf': bool(row[6]),
                        'has_full_text': bool(row[7]),
                        'pdf_filename': row[8],
                        'pdf_url': row[9],
                    }
                    for row in rows
                ]

    except Exception as e:
        logger.error(f"Error in semantic search: {e}", exc_info=True)
        raise


def search_documents(
    query: str,
    limit: int = SEARCH_RESULT_LIMIT
) -> List[Dict]:
    """
    Search documents by PMID, DOI, or title.

    An all-digit query is treated as a PMID and matches only PubMed rows
    (``external_id`` of other sources is not a PMID); it does not fall back
    to a title search.

    Args:
        query: Search query (PMID, DOI, or title keywords)
        limit: Maximum number of results to return

    Returns:
        List of document dictionaries with id, title, pmid, doi, year,
        has_pdf, has_full_text, pdf_filename, pdf_url. ``pmid`` is ``None``
        for non-PubMed rows.

    Raises:
        Exception: Database errors are logged and re-raised, so callers can
            tell a failure from an empty result.
    """
    try:
        db_manager = get_db_manager()
        with db_manager.get_connection() as conn:
            with conn.cursor() as cur:
                pubmed_id = pubmed_source_id(db_manager)
                # Common SELECT columns (first placeholder: PubMed source_id)
                select_cols = f"""
                    id, title, {pmid_select_expr()} as pmid, doi,
                    EXTRACT(YEAR FROM publication_date)::INTEGER as year,
                    pdf_filename IS NOT NULL AND pdf_filename != '' as has_pdf,
                    full_text IS NOT NULL AND full_text != '' as has_full_text,
                    pdf_filename,
                    pdf_url
                """

                # Try PMID first (numeric) - stored in external_id of PubMed rows
                if query.isdigit():
                    cur.execute(f"""
                        SELECT {select_cols}
                        FROM public.document
                        WHERE external_id = %s AND source_id = %s
                        LIMIT %s
                    """, (pubmed_id, query, pubmed_id, limit))
                # Try DOI pattern
                elif query.startswith('10.') or '/' in query:
                    cur.execute(f"""
                        SELECT {select_cols}
                        FROM public.document
                        WHERE doi ILIKE %s
                        LIMIT %s
                    """, (pubmed_id, f'%{query}%', limit))
                # Title search
                else:
                    cur.execute(f"""
                        SELECT {select_cols}
                        FROM public.document
                        WHERE title ILIKE %s
                        ORDER BY publication_date DESC NULLS LAST
                        LIMIT %s
                    """, (pubmed_id, f'%{query}%', limit))

                rows = cur.fetchall()
                return [
                    {
                        'id': row[0],
                        'title': row[1],
                        'pmid': row[2],
                        'doi': row[3],
                        'year': row[4],
                        'has_pdf': bool(row[5]),
                        'has_full_text': bool(row[6]),
                        'pdf_filename': row[7],
                        'pdf_url': row[8],
                    }
                    for row in rows
                ]

    except Exception as e:
        logger.error(f"Error searching documents: {e}", exc_info=True)
        raise


def get_recent_assessments(
    limit: int = RECENT_ASSESSMENTS_LIMIT,
    current_version: Optional[str] = None,
    study_types: Optional[Iterable[str]] = None,
) -> List[Dict]:
    """
    Get recently assessed documents.

    Args:
        limit: Maximum number of results to return
        current_version: The assessor version in use; an assessment of
            another version gets a ``reassess_reason``, or is left out when
            the paper also has one of this version, which the cache serves
            (default: not checked)
        study_types: Study types of the configured hierarchy, as for
            ``get_cached_assessment``

    Returns:
        List of dictionaries with assessment info and document metadata
        (``pmid`` is ``None`` for non-PubMed documents). ``reassess_reason``
        says why ``get_cached_assessment`` would not serve the assessment, so
        that its ``final_weight`` is not a result to show (see
        ``failure_placeholder_reason``); ``None`` when it would.

    Raises:
        Exception: Database errors are logged and re-raised, so callers can
            tell a failure from an empty result.
    """
    try:
        db_manager = get_db_manager()
        with db_manager.get_connection() as conn:
            with conn.cursor() as cur:
                cur.execute(f"""
                    SELECT
                        a.document_id,
                        d.title,
                        {pmid_select_expr('d')} as pmid,
                        d.doi,
                        a.final_weight,
                        a.assessed_at,
                        a.assessor_version,
                        (SELECT COALESCE(jsonb_agg(jsonb_build_array(
                                    ad.dimension, ad.component, ad.extracted_value,
                                    ad.score_contribution, ad.evidence_text, ad.reasoning
                                ) ORDER BY ad.detail_id), '[]'::jsonb)
                         FROM paper_weights.assessment_details ad
                         WHERE ad.assessment_id = a.assessment_id) AS details
                    FROM paper_weights.assessments a
                    JOIN public.document d ON a.document_id = d.id
                    ORDER BY a.assessed_at DESC
                    LIMIT %s
                """, (pubmed_source_id(db_manager), limit))

                rows = cur.fetchall()
                # Papers the current version has assessed: their older rows
                # are history, not assessments waiting to be re-run
                current = {row[0] for row in rows if row[6] == current_version}
                return [
                    {
                        'document_id': row[0],
                        'title': row[1],
                        'pmid': row[2],
                        'doi': row[3],
                        'final_weight': row[4],
                        'assessed_at': row[5],
                        'version': row[6],
                        'reassess_reason': (
                            f"it was assessed by version {row[6]}, not {current_version}"
                            if current_version and row[6] != current_version
                            else failure_placeholder_reason(row[7], study_types)
                        ),
                    }
                    for row in rows
                    if row[6] == current_version or row[0] not in current
                ]

    except Exception as e:
        logger.error(f"Error fetching recent assessments: {e}", exc_info=True)
        raise


def get_document_for_viewer(document_id: int) -> Optional[Dict]:
    """
    Get document data needed for the document viewer tab.

    Includes title, full_text, pdf_filename, and publication_date
    for resolving PDF path.

    Args:
        document_id: Database ID of document

    Returns:
        Document dict with viewer-relevant fields, or None if not found

    Raises:
        Exception: Database errors are logged and re-raised, so callers can
            tell a failure from an empty result.
    """
    try:
        db_manager = get_db_manager()
        with db_manager.get_connection() as conn:
            with conn.cursor() as cur:
                cur.execute("""
                    SELECT
                        id, title, full_text, pdf_filename,
                        EXTRACT(YEAR FROM publication_date)::INTEGER as year
                    FROM public.document
                    WHERE id = %s
                """, (document_id,))

                row = cur.fetchone()
                if row:
                    return {
                        'id': row[0],
                        'title': row[1],
                        'full_text': row[2],
                        'pdf_filename': row[3],
                        'year': row[4]
                    }
                return None

    except Exception as e:
        logger.error(f"Error fetching document for viewer: {e}", exc_info=True)
        raise


def get_document_metadata(document_id: int) -> Optional[Dict]:
    """
    Get document metadata by ID.

    Args:
        document_id: Database ID of document

    Returns:
        Document metadata dictionary or None if not found (``pmid`` is
        ``None`` for non-PubMed documents)

    Raises:
        Exception: Database errors are logged and re-raised, so callers can
            tell a failure from an empty result.
    """
    try:
        db_manager = get_db_manager()
        with db_manager.get_connection() as conn:
            with conn.cursor() as cur:
                cur.execute(f"""
                    SELECT
                        id, title, abstract, {pmid_select_expr()} as pmid, doi, authors,
                        EXTRACT(YEAR FROM publication_date)::INTEGER as year
                    FROM public.document
                    WHERE id = %s
                """, (pubmed_source_id(db_manager), document_id))

                row = cur.fetchone()
                if row:
                    return {
                        'id': row[0],
                        'title': row[1],
                        'abstract': row[2],
                        'pmid': row[3],
                        'doi': row[4],
                        'authors': row[5],
                        'year': row[6]
                    }
                return None

    except Exception as e:
        logger.error(f"Error fetching document metadata: {e}", exc_info=True)
        raise


__all__ = [
    'get_cached_assessment',
    'store_assessment',
    'get_document',
    'check_replication_status',
    'search_documents',
    'semantic_search_documents',
    'get_recent_assessments',
    'failure_placeholder_reason',
    'get_document_for_viewer',
    'get_document_metadata',
    'SEARCH_RESULT_LIMIT',
    'RECENT_ASSESSMENTS_LIMIT',
    'DEFAULT_SEMANTIC_THRESHOLD',
]
