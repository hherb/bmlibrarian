"""Tests for database persistence in PaperWeightAssessmentAgent

This test module covers:
- Cache retrieval (get_cached_assessment)
- Cache invalidation on version change
- Assessment storage (store_assessment)
- Final weight calculation
- Error handling
"""

import os
from typing import Any

import pytest
from datetime import datetime
from unittest.mock import MagicMock, patch
from bmlibrarian.agents.paper_weight import (
    PaperWeightAssessmentAgent,
    PaperWeightResult,
    DimensionScore,
    AssessmentDetail,
    calculate_methodological_quality_score,
    calculate_risk_of_bias_score,
    check_replication_status,
    get_cached_assessment,
    get_recent_assessments,
    prepare_text_for_analysis,
    store_assessment,
)
from bmlibrarian.agents.paper_weight.db import failure_placeholder_reason
from bmlibrarian.agents.paper_weight.extractors import extract_study_type
from bmlibrarian.agents.paper_weight.llm_assessors import (
    MQ_COMPONENTS,
    ROB_COMPONENTS,
    extract_mq_from_study_assessment,
    extract_rob_from_study_assessment,
)
from bmlibrarian.db_test_guard import is_protected_database

TRUNCATION_MARKER = "\n\n[Text truncated...]"
AGENT_MODULE = 'bmlibrarian.agents.paper_weight.agent'
# One reply that satisfies both the MQ and the RoB component checks
ASSESSOR_REPLY = {name: {'score': 1.0} for name in MQ_COMPONENTS + ROB_COMPONENTS}


def failing_db() -> Any:
    """Patch the paper-weight DB layer so every connection attempt fails."""
    manager = MagicMock()
    manager.get_connection.side_effect = Exception('Database connection failed')
    return patch('bmlibrarian.agents.paper_weight.db.get_db_manager', return_value=manager)


@pytest.fixture
def agent():
    """Create agent instance for testing (the constructor does not touch the database)"""
    return PaperWeightAssessmentAgent(show_model_info=False)


@pytest.fixture
def sample_result():
    """Create sample result for testing"""
    study_design = DimensionScore('study_design', 8.0)
    study_design.add_detail('study_type', 'rct', 8.0, reasoning='RCT detected')

    sample_size = DimensionScore('sample_size', 7.5)
    sample_size.add_detail('extracted_n', '450', 5.5, reasoning='Log10(450) * 2 = 5.3')
    sample_size.add_detail('power_calculation', 'yes', 2.0, reasoning='Power calculation mentioned')

    methodological_quality = DimensionScore('methodological_quality', 6.5)
    methodological_quality.add_detail(
        'randomization', '2.0', 2.0,
        evidence='computer-generated random numbers',
        reasoning='Proper randomization'
    )
    methodological_quality.add_detail(
        'blinding', '2.0', 2.0,
        evidence='double-blind',
        reasoning='Double-blind design'
    )
    for component in MQ_COMPONENTS[2:]:
        methodological_quality.add_detail(component, '0.625', 0.625, reasoning='Partly reported')

    risk_of_bias = DimensionScore('risk_of_bias', 7.0)
    risk_of_bias.add_detail(
        'selection_bias', 'low (2.5)', 2.5,
        evidence='random sampling',
        reasoning='Low risk of selection bias'
    )
    for component in ROB_COMPONENTS[1:]:
        risk_of_bias.add_detail(component, 'low (1.5)', 1.5, reasoning='Low risk')

    replication_status = DimensionScore('replication_status', 0.0)
    replication_status.add_detail(
        'replication_count', '0', 0.0,
        reasoning='No confirming replications found'
    )

    return PaperWeightResult(
        document_id=99999,  # Test document ID
        assessor_version='1.0.0',
        assessed_at=datetime.now(),
        study_design=study_design,
        sample_size=sample_size,
        methodological_quality=methodological_quality,
        risk_of_bias=risk_of_bias,
        replication_status=replication_status,
        final_weight=7.2,
        dimension_weights={
            'study_design': 0.25,
            'sample_size': 0.15,
            'methodological_quality': 0.30,
            'risk_of_bias': 0.20,
            'replication_status': 0.10
        },
        study_type='rct',
        sample_size_n=450
    )


class TestComputeFinalWeight:
    """Tests for final weight calculation"""

    def test_compute_final_weight_default_weights(self, agent):
        """Test final weight calculation with default weights"""
        dimension_scores = {
            'study_design': DimensionScore('study_design', 8.0),
            'sample_size': DimensionScore('sample_size', 7.0),
            'methodological_quality': DimensionScore('methodological_quality', 6.0),
            'risk_of_bias': DimensionScore('risk_of_bias', 7.0),
            'replication_status': DimensionScore('replication_status', 5.0)
        }

        # Default weights: 0.25, 0.15, 0.30, 0.20, 0.10
        # Expected: 8.0*0.25 + 7.0*0.15 + 6.0*0.30 + 7.0*0.20 + 5.0*0.10
        #         = 2.0 + 1.05 + 1.8 + 1.4 + 0.5 = 6.75

        final_weight = agent._compute_final_weight(dimension_scores)

        assert final_weight == pytest.approx(6.75, abs=0.01)

    def test_compute_final_weight_capped_at_10(self, agent):
        """Test that final weight is capped at 10.0"""
        # All perfect scores
        dimension_scores = {
            'study_design': DimensionScore('study_design', 10.0),
            'sample_size': DimensionScore('sample_size', 10.0),
            'methodological_quality': DimensionScore('methodological_quality', 10.0),
            'risk_of_bias': DimensionScore('risk_of_bias', 10.0),
            'replication_status': DimensionScore('replication_status', 10.0)
        }

        final_weight = agent._compute_final_weight(dimension_scores)

        # 10*(0.25+0.15+0.30+0.20+0.10) = 10*1.0 = 10.0
        assert final_weight == 10.0

    def test_compute_final_weight_minimum_zero(self, agent):
        """Test that final weight has minimum of 0.0"""
        # All zero scores
        dimension_scores = {
            'study_design': DimensionScore('study_design', 0.0),
            'sample_size': DimensionScore('sample_size', 0.0),
            'methodological_quality': DimensionScore('methodological_quality', 0.0),
            'risk_of_bias': DimensionScore('risk_of_bias', 0.0),
            'replication_status': DimensionScore('replication_status', 0.0)
        }

        final_weight = agent._compute_final_weight(dimension_scores)

        assert final_weight == 0.0


class TestResultSerialization:
    """Tests for result serialization methods"""

    def test_result_to_dict(self, sample_result):
        """Test PaperWeightResult.to_dict() serialization"""
        result_dict = sample_result.to_dict()

        assert result_dict['document_id'] == 99999
        assert result_dict['assessor_version'] == '1.0.0'
        assert result_dict['study_design_score'] == 8.0
        assert result_dict['sample_size_score'] == 7.5
        assert result_dict['methodological_quality_score'] == 6.5
        assert result_dict['risk_of_bias_score'] == 7.0
        assert result_dict['replication_status_score'] == 0.0
        assert result_dict['final_weight'] == 7.2
        assert result_dict['study_type'] == 'rct'
        assert result_dict['sample_size'] == 450

    def test_get_all_details(self, sample_result):
        """Test collecting all assessment details"""
        all_details = sample_result.get_all_details()

        # Should have all details from all dimensions
        assert len(all_details) >= 5  # At least 5 details added in fixture

        # Check dimensions are present
        dimensions = set(d.dimension for d in all_details)
        assert 'study_design' in dimensions
        assert 'sample_size' in dimensions
        assert 'methodological_quality' in dimensions
        assert 'risk_of_bias' in dimensions
        assert 'replication_status' in dimensions

    def test_result_to_markdown(self, sample_result):
        """Test markdown report generation"""
        markdown = sample_result.to_markdown()

        assert '# Paper Weight Assessment Report' in markdown
        assert 'Document ID:** 99999' in markdown
        assert 'Study Type:** rct' in markdown
        assert 'Sample Size:** 450' in markdown
        assert 'Final Weight: 7.20/10' in markdown
        assert '### Study Design: 8.00/10' in markdown


class TestDimensionScore:
    """Tests for DimensionScore operations"""

    def test_add_detail(self):
        """Test adding details to a dimension score"""
        score = DimensionScore('test_dimension', 5.0)

        score.add_detail(
            component='test_component',
            value='test_value',
            contribution=2.5,
            evidence='test evidence',
            reasoning='test reasoning'
        )

        assert len(score.details) == 1
        detail = score.details[0]
        assert detail.dimension == 'test_dimension'
        assert detail.component == 'test_component'
        assert detail.extracted_value == 'test_value'
        assert detail.score_contribution == 2.5
        assert detail.evidence_text == 'test evidence'
        assert detail.reasoning == 'test reasoning'

    def test_to_dict(self):
        """Test DimensionScore.to_dict() serialization"""
        score = DimensionScore('test_dimension', 7.5)
        score.add_detail('comp1', 'val1', 3.0)
        score.add_detail('comp2', 'val2', 4.5)

        result = score.to_dict()

        assert result['dimension_name'] == 'test_dimension'
        assert result['score'] == 7.5
        assert len(result['details']) == 2


class TestErrorHandling:
    """A failed assessment raises and is never stored (#275, #345, #347)."""

    @staticmethod
    def _score(name: str) -> DimensionScore:
        """Return a valid dimension score for patched assessment steps."""
        return DimensionScore(name, 7.0)

    def test_cache_lookup_db_failure_raises(
        self, agent: PaperWeightAssessmentAgent
    ) -> None:
        """A failed cache read is reported, not followed by a fresh assessment (#275)."""
        with failing_db(), \
             patch(f'{AGENT_MODULE}.get_document') as get_doc, \
             patch(f'{AGENT_MODULE}.store_assessment') as store, \
             pytest.raises(Exception, match='Database connection failed'):
            agent.assess_paper(42)

        get_doc.assert_not_called()
        store.assert_not_called()

    def test_replication_db_failure_is_not_stored_as_score(
        self, agent: PaperWeightAssessmentAgent
    ) -> None:
        """A failed replication query no longer becomes a stored 0 score (#275)."""
        score = self._score
        with failing_db(), \
             patch(f'{AGENT_MODULE}.get_document', return_value={'id': 42, 'abstract': 'x'}), \
             patch(f'{AGENT_MODULE}.extract_study_type_llm', return_value=score('study_design')), \
             patch(f'{AGENT_MODULE}.extract_sample_size_llm', return_value=score('sample_size')), \
             patch.object(agent, '_assess_methodological_quality',
                          return_value=score('methodological_quality')), \
             patch.object(agent, '_assess_risk_of_bias', return_value=score('risk_of_bias')), \
             patch(f'{AGENT_MODULE}.store_assessment') as store, \
             pytest.raises(Exception, match='Database connection failed'):
            agent.assess_paper(42, force_reassess=True)

        store.assert_not_called()

    @pytest.mark.parametrize('failing_step', ['methodological quality', 'risk of bias'])
    def test_llm_assessor_failure_is_not_stored(
        self, agent: PaperWeightAssessmentAgent, failing_step: str
    ) -> None:
        """An LLM assessor failure is no longer stored as a neutral 5.0 score (#345)."""
        score = self._score

        def generate(prompt: str, retry_context: str, **kwargs: Any) -> dict:
            """Fail only the step under test."""
            if retry_context.startswith(failing_step):
                raise RuntimeError('LLM timeout')
            return ASSESSOR_REPLY

        with patch(f'{AGENT_MODULE}.get_cached_assessment', return_value=None), \
             patch(f'{AGENT_MODULE}.get_document', return_value={'id': 42, 'abstract': 'x'}), \
             patch(f'{AGENT_MODULE}.extract_study_type_llm', return_value=score('study_design')), \
             patch(f'{AGENT_MODULE}.extract_sample_size_llm', return_value=score('sample_size')), \
             patch(f'{AGENT_MODULE}.check_replication_status',
                   return_value=score('replication_status')), \
             patch.object(agent, '_generate_and_parse_json', side_effect=generate), \
             patch(f'{AGENT_MODULE}.store_assessment') as store, \
             pytest.raises(RuntimeError, match='LLM timeout'):
            agent.assess_paper(42)

        store.assert_not_called()

    def test_embedding_db_failure_names_real_cause(
        self, agent: PaperWeightAssessmentAgent
    ) -> None:
        """A DB error while checking chunks is not reported as 'embedding failed' (#347)."""
        manager = MagicMock()
        manager.get_connection.side_effect = Exception('Database connection failed')
        with patch('bmlibrarian.database.get_db_manager', return_value=manager), \
             patch(f'{AGENT_MODULE}.get_cached_assessment', return_value=None), \
             patch(f'{AGENT_MODULE}.get_document',
                   return_value={'id': 42, 'abstract': 'x', 'full_text': 'body'}), \
             patch(f'{AGENT_MODULE}.store_assessment') as store, \
             pytest.raises(Exception, match='Database connection failed'):
            agent.assess_paper(42)

        store.assert_not_called()

    def test_legacy_validation_db_failure_is_not_stored(
        self, agent: PaperWeightAssessmentAgent
    ) -> None:
        """Legacy mode: a chunk-query failure aborts instead of storing unvalidated (#347)."""
        manager = MagicMock()
        manager.get_connection.side_effect = Exception('Database connection failed')
        with patch('bmlibrarian.database.get_db_manager', return_value=manager), \
             patch(f'{AGENT_MODULE}.get_cached_assessment', return_value=None), \
             patch(f'{AGENT_MODULE}.get_document',
                   return_value={'id': 42, 'abstract': 'A randomized controlled trial.'}), \
             patch(f'{AGENT_MODULE}.store_assessment') as store, \
             pytest.raises(Exception, match='Database connection failed'):
            agent.assess_paper(42, use_llm_extraction=False)

        store.assert_not_called()

    def test_successful_assessment_is_stored(
        self, agent: PaperWeightAssessmentAgent
    ) -> None:
        """Positive control: a successful run is stored once, so the not-stored tests mean something."""
        score = self._score
        with patch(f'{AGENT_MODULE}.get_cached_assessment', return_value=None), \
             patch(f'{AGENT_MODULE}.get_document', return_value={'id': 42, 'abstract': 'x'}), \
             patch(f'{AGENT_MODULE}.extract_study_type_llm', return_value=score('study_design')), \
             patch(f'{AGENT_MODULE}.extract_sample_size_llm', return_value=score('sample_size')), \
             patch(f'{AGENT_MODULE}.check_replication_status',
                   return_value=score('replication_status')), \
             patch.object(agent, '_generate_and_parse_json', return_value=ASSESSOR_REPLY), \
             patch(f'{AGENT_MODULE}.store_assessment') as store:
            result = agent.assess_paper(42)

        store.assert_called_once_with(result, db_manager=None)
        assert result.methodological_quality.score == len(MQ_COMPONENTS)

    def test_malformed_assessor_reply_is_not_stored(
        self, agent: PaperWeightAssessmentAgent
    ) -> None:
        """Valid JSON without the requested components is not stored as a 0 score (#345)."""
        score = self._score
        with patch(f'{AGENT_MODULE}.get_cached_assessment', return_value=None), \
             patch(f'{AGENT_MODULE}.get_document', return_value={'id': 42, 'abstract': 'x'}), \
             patch(f'{AGENT_MODULE}.extract_study_type_llm', return_value=score('study_design')), \
             patch(f'{AGENT_MODULE}.extract_sample_size_llm', return_value=score('sample_size')), \
             patch.object(agent, '_generate_and_parse_json', return_value={}), \
             patch(f'{AGENT_MODULE}.store_assessment') as store, \
             pytest.raises(ValueError, match='missing a numeric score'):
            agent.assess_paper(42)

        store.assert_not_called()

    def test_legacy_validation_llm_failure_is_recorded(
        self, agent: PaperWeightAssessmentAgent
    ) -> None:
        """Legacy mode: an LLM validation error is audited as 'validation_failed', not 'valid'."""
        score = self._score
        agent._llm_client = MagicMock()
        agent._llm_client.generate.side_effect = RuntimeError('LLM timeout')
        validators = 'bmlibrarian.agents.paper_weight.validators'
        with patch(f'{AGENT_MODULE}.get_cached_assessment', return_value=None), \
             patch(f'{AGENT_MODULE}.get_document',
                   return_value={'id': 42, 'abstract': 'A randomized controlled trial of 120 adults.'}), \
             patch(f'{AGENT_MODULE}.get_all_document_chunks', return_value=[]), \
             patch(f'{validators}.search_chunks_by_query', return_value=[]), \
             patch(f'{validators}.get_all_document_chunks', return_value=[]), \
             patch.object(agent, '_generate_and_parse_json', return_value=ASSESSOR_REPLY), \
             patch(f'{AGENT_MODULE}.check_replication_status',
                   return_value=score('replication_status')), \
             patch(f'{AGENT_MODULE}.store_assessment') as store:
            result = agent.assess_paper(42, use_llm_extraction=False)

        store.assert_called_once()
        for dimension in (result.study_design, result.sample_size):
            validation = next(d for d in dimension.details if d.component == 'llm_validation')
            assert validation.extracted_value == 'validation_failed'
            assert 'LLM timeout' in validation.reasoning

    def test_full_paper_ingestion_failure_raises(
        self, agent: PaperWeightAssessmentAgent, tmp_path: Any
    ) -> None:
        """A failed PDF ingestion raises instead of returning a 0.0 result."""
        ingestor = MagicMock()
        ingestor.ingest_pdf_immediate.return_value = MagicMock(
            success=False, error_message='bad pdf'
        )
        with patch(f'{AGENT_MODULE}.get_document', return_value={'id': 42}), \
             patch('bmlibrarian.importers.pdf_ingestor.PDFIngestor', return_value=ingestor), \
             pytest.raises(RuntimeError, match='PDF ingestion failed: bad pdf'):
            agent.assess_full_paper(42, pdf_path=tmp_path / 'paper.pdf')


class TestLLMJSONParsing:
    """Tests for LLM response JSON parsing"""

    def test_parse_json_with_markdown_block(self, agent):
        """Test parsing JSON wrapped in markdown code block"""
        response = '''```json
{
    "randomization": {"score": 2.0, "evidence": "computer-generated", "reasoning": "Proper method"},
    "blinding": {"score": 2.0, "evidence": "double-blind", "reasoning": "Participants and assessors"}
}
```'''
        result = agent._parse_json_response(response)

        assert result['randomization']['score'] == 2.0
        assert result['blinding']['score'] == 2.0

    def test_parse_bare_json(self, agent):
        """Test parsing bare JSON without markdown"""
        response = '''{
    "randomization": {"score": 2.0, "evidence": "test", "reasoning": "test"},
    "blinding": {"score": 3.0, "evidence": "test", "reasoning": "test"}
}'''
        result = agent._parse_json_response(response)

        assert result['randomization']['score'] == 2.0
        assert result['blinding']['score'] == 3.0

    def test_parse_json_with_extra_text(self, agent):
        """Test parsing JSON with surrounding text"""
        response = '''Here is the analysis:
{
    "test_component": {"score": 1.5, "evidence": "found", "reasoning": "good"}
}
That concludes the assessment.'''
        result = agent._parse_json_response(response)

        assert result['test_component']['score'] == 1.5

    def test_parse_invalid_json_raises(self, agent):
        """Test that invalid JSON raises ValueError"""
        response = "This is not JSON at all"

        with pytest.raises(ValueError, match="Could not parse JSON"):
            agent._parse_json_response(response)

    def test_parse_malformed_json_raises(self, agent):
        """Test that malformed JSON raises ValueError"""
        response = '{"incomplete": {"score": '

        with pytest.raises(ValueError):
            agent._parse_json_response(response)


class TestMethodologicalQualityScoring:
    """Tests for methodological quality score calculation"""

    def test_calculate_mq_score_perfect(self, agent):
        """Test MQ score calculation with perfect scores"""
        components = {
            "randomization": {"score": 2.0, "evidence": "proper", "reasoning": "good"},
            "blinding": {"score": 3.0, "evidence": "triple", "reasoning": "excellent"},
            "allocation_concealment": {"score": 1.5, "evidence": "sealed", "reasoning": "proper"},
            "protocol_preregistration": {"score": 1.5, "evidence": "NCT123", "reasoning": "registered"},
            "itt_analysis": {"score": 1.0, "evidence": "ITT", "reasoning": "proper"},
            "attrition_handling": {"score": 1.0, "evidence": "5%", "reasoning": "excellent"}
        }

        result = calculate_methodological_quality_score(components)

        assert result.dimension_name == 'methodological_quality'
        assert result.score == 10.0  # Perfect score (sum = 10.0)
        assert len(result.details) == 6

    def test_calculate_mq_score_capped(self, agent):
        """Test that MQ score is capped at 10.0"""
        # Artificially high scores that would sum > 10
        components = {name: {"score": 6.0} for name in MQ_COMPONENTS}

        result = calculate_methodological_quality_score(components)

        assert result.score == 10.0  # Should be capped


class TestRiskOfBiasScoring:
    """Tests for risk of bias score calculation"""

    def test_calculate_rob_score(self, agent):
        """Test RoB score calculation"""
        components = {
            "selection_bias": {"score": 2.5, "risk_level": "low", "evidence": "random", "reasoning": "good"},
            "performance_bias": {"score": 2.5, "risk_level": "low", "evidence": "blinded", "reasoning": "good"},
            "detection_bias": {"score": 2.0, "risk_level": "low", "evidence": "blinded", "reasoning": "good"},
            "reporting_bias": {"score": 2.5, "risk_level": "low", "evidence": "protocol", "reasoning": "good"}
        }

        result = calculate_risk_of_bias_score(components)

        assert result.dimension_name == 'risk_of_bias'
        assert result.score == pytest.approx(9.5, abs=0.01)
        assert len(result.details) == 4

        # Check that value includes risk level
        assert 'low' in result.details[0].extracted_value


class TestTextPreparation:
    """Tests for document text preparation"""

    def test_prepare_text_with_full_text(self, agent):
        """Test text preparation when full text is available"""
        document = {
            'title': 'Test Paper',
            'abstract': 'Short abstract',
            'full_text': 'Long full text content here'
        }

        text = prepare_text_for_analysis(document, agent.MAX_TEXT_LENGTH)

        assert 'TITLE: Test Paper' in text
        assert 'FULL TEXT:' in text
        assert 'Long full text content' in text
        assert 'ABSTRACT:' not in text  # Should use full text, not abstract

    def test_prepare_text_abstract_fallback(self, agent):
        """Test text preparation falls back to abstract when no full text"""
        document = {
            'title': 'Test Paper',
            'abstract': 'Abstract content here',
            'full_text': ''
        }

        text = prepare_text_for_analysis(document, agent.MAX_TEXT_LENGTH)

        assert 'TITLE: Test Paper' in text
        assert 'ABSTRACT:' in text
        assert 'Abstract content here' in text

    def test_prepare_text_length_limit(self, agent):
        """Test that text preparation limits length"""
        document = {
            'title': 'Test',
            'abstract': 'A' * 10000,  # Very long abstract
            'full_text': ''
        }

        text = prepare_text_for_analysis(document, agent.MAX_TEXT_LENGTH)

        assert len(text) <= agent.MAX_TEXT_LENGTH + len(TRUNCATION_MARKER)
        assert text.endswith(TRUNCATION_MARKER)

    def test_prepare_text_handles_none(self, agent):
        """Test text preparation handles None values"""
        document = {
            'title': None,
            'abstract': None,
            'full_text': None
        }

        text = prepare_text_for_analysis(document, agent.MAX_TEXT_LENGTH)

        assert 'TITLE:' in text
        assert 'ABSTRACT:' in text


class TestGetDimensionWeights:
    """Tests for dimension weight retrieval"""

    def test_get_dimension_weights_default(self, agent):
        """Test getting default dimension weights"""
        weights = agent.get_dimension_weights()

        assert weights['study_design'] == 0.25
        assert weights['sample_size'] == 0.15
        assert weights['methodological_quality'] == 0.30
        assert weights['risk_of_bias'] == 0.20
        assert weights['replication_status'] == 0.10

        # Weights should sum to 1.0
        total = sum(weights.values())
        assert total == pytest.approx(1.0, abs=0.001)


# Database Integration Tests (require database connection)
# These are marked with @pytest.mark.requires_database

@pytest.mark.requires_database
class TestDatabasePersistence:
    """Integration tests for database persistence (require a writable dev database).

    They write to paper_weights.assessments, so they only run when the configured
    database (BMLIBRARIAN_ENV_FILE) is a development database; document 99999 must
    exist there (foreign key to public.document).
    """

    @pytest.fixture
    def db_agent(self):
        """Create agent with real database connection (skips on a protected database)"""
        db_name = os.getenv("POSTGRES_DB", "knowledgebase")
        if is_protected_database(db_name):
            pytest.skip(f"needs a writable development database, {db_name!r} is protected")
        return PaperWeightAssessmentAgent(show_model_info=False)

    def test_store_and_retrieve_assessment(self, db_agent, sample_result):
        """Test storing and retrieving assessment from database"""
        # Store assessment
        store_assessment(sample_result)

        # Retrieve from cache
        cached = get_cached_assessment(sample_result.document_id, sample_result.assessor_version)

        assert cached is not None
        assert cached.document_id == sample_result.document_id
        assert cached.final_weight == pytest.approx(sample_result.final_weight, abs=0.01)
        assert cached.study_type == sample_result.study_type
        assert cached.sample_size_n == sample_result.sample_size_n

        # Verify dimension scores
        assert cached.study_design.score == pytest.approx(sample_result.study_design.score, abs=0.01)
        assert cached.sample_size.score == pytest.approx(sample_result.sample_size.score, abs=0.01)

        # Verify details were stored
        assert len(cached.study_design.details) > 0
        assert len(cached.sample_size.details) > 0

    def test_recent_list_agrees_with_the_cache(self, db_agent, sample_result):
        """Recent Assessments flags the stored assessment iff the cache refuses it (#414)."""
        sample_result.assessed_at = datetime.now()
        store_assessment(sample_result)
        version = sample_result.assessor_version

        listed = [r for r in get_recent_assessments(current_version=version)
                  if r['document_id'] == sample_result.document_id]
        served = get_cached_assessment(sample_result.document_id, version)

        assert len(listed) == 1
        assert (listed[0]['reassess_reason'] is None) == (served is not None)

    def test_cache_invalidation_on_version_change(self, db_agent, sample_result):
        """Test that cache is invalidated when version changes"""
        # Store with version 1.0.0
        store_assessment(sample_result)

        # Should retrieve with same version
        cached = get_cached_assessment(sample_result.document_id, sample_result.assessor_version)
        assert cached is not None

        # Should NOT retrieve with a different version
        cached = get_cached_assessment(sample_result.document_id, '2.0.0')
        assert cached is None

    def test_upsert_behavior(self, db_agent, sample_result):
        """Test that storing same document_id + version updates existing record"""
        # Store initial assessment
        store_assessment(sample_result)

        # Modify the result
        modified_result = sample_result
        modified_result.final_weight = 8.5
        modified_result.assessed_at = datetime.now()

        # Store again (should update, not insert duplicate)
        store_assessment(modified_result)

        # Retrieve and verify it was updated
        cached = get_cached_assessment(sample_result.document_id, sample_result.assessor_version)
        assert cached is not None
        assert cached.final_weight == pytest.approx(8.5, abs=0.01)


@pytest.mark.requires_database
class TestReplicationStatusLookup:
    """Tests for replication status database lookup"""

    @pytest.fixture
    def db_agent(self):
        """Create agent with real database connection"""
        return PaperWeightAssessmentAgent(show_model_info=False)

    def test_no_replications_returns_zero(self, db_agent):
        """Test that document with no replications returns 0 score"""
        # Use a document ID that likely has no replications
        result = check_replication_status(999999999)

        assert result.dimension_name == 'replication_status'
        assert result.score == 0.0
        assert len(result.details) == 1
        assert result.details[0].extracted_value == '0'


def _components(dimension: str, names: tuple, reasoning: str = 'LLM') -> list:
    """Detail rows of one MQ/RoB dimension with the given components."""
    return [(dimension, name, '1.0', 1.0, None, reasoning) for name in names]


class TestPlaceholderCacheRows:
    """Cached placeholder scores from failed assessments are re-assessed (#351)."""

    ASSESSMENT_ROW = (
        7, 42, datetime.now(), '1.0.0', 5.0, 0.0, 5.0, 5.0, 0.0, 3.5,
        '{"study_design": 0.25}', 'unknown', None,
    )
    REAL_DETAIL = ('study_design', 'study_type', 'rct', 8.0, None, 'RCT detected')
    MQ_DETAILS = _components('methodological_quality', MQ_COMPONENTS)
    # Every stored assessment has MQ rows
    REAL_DETAILS = [REAL_DETAIL, *MQ_DETAILS]

    @staticmethod
    def _db(details: list) -> Any:
        """Patch the DB layer to return one assessment row with ``details``."""
        cur = MagicMock()
        cur.fetchone.return_value = TestPlaceholderCacheRows.ASSESSMENT_ROW
        cur.fetchall.return_value = details
        manager = MagicMock()
        conn = manager.get_connection.return_value.__enter__.return_value
        conn.cursor.return_value.__enter__.return_value = cur
        return patch('bmlibrarian.agents.paper_weight.db.get_db_manager', return_value=manager)

    @pytest.mark.parametrize('placeholder', [
        ('error', 'error', 'assessment_failed', 0.0, None, 'boom'),
        ('methodological_quality', 'error', 'assessment_failed', 5.0, None,
         'LLM assessment failed: timeout'),
        ('study_design', 'study_type', 'unknown', 5.0, None,
         'LLM extraction failed, assigned neutral score'),
        ('sample_size', 'extracted_n', 'not_found', 0.0, None, 'LLM extraction failed'),
        ('sample_size', 'extracted_n', 'not_found', 0.0, None,
         'No document text available for LLM extraction'),
    ])
    def test_placeholder_row_is_not_served(self, placeholder: tuple) -> None:
        """A row whose audit trail marks a failure reads as not cached."""
        with self._db([self.REAL_DETAIL, placeholder]):
            assert get_cached_assessment(42, '1.0.0') is None

    def test_real_row_is_served(self) -> None:
        """Real findings ('unknown' study type, no sample size) stay cached."""
        details = [
            *self.REAL_DETAILS,
            ('study_design', 'study_type', 'unknown', 0.0, None, 'Design not reported'),
            ('sample_size', 'extracted_n', 'not_found', 0.0, None, 'No sample size reported'),
        ]
        with self._db(details):
            cached = get_cached_assessment(42, '1.0.0')
        assert cached is not None and cached.final_weight == 3.5

    @pytest.mark.parametrize('details, reason', [
        # Off-hierarchy study type, scored a neutral 5.0 before #349
        ([*REAL_DETAILS, ('study_design', 'study_type', 'cohort study', 5.0, None, 'LLM')],
         'not in the hierarchy'),
        # MQ reply missing a component (it counted as 0)
        ([REAL_DETAIL, *_components('methodological_quality', MQ_COMPONENTS[1:])],
         'methodological_quality components'),
        # MQ reply without dict values, which wrote no rows and scored 0
        ([REAL_DETAIL], 'no methodological quality rows'),
        # RoB reply with an extra key (it added points)
        ([*REAL_DETAILS, *_components('risk_of_bias', ROB_COMPONENTS + ('funding_bias',))],
         'risk_of_bias components'),
    ], ids=['off_hierarchy_study_type', 'mq_missing_component', 'mq_no_rows',
            'rob_extra_component'])
    def test_malformed_unmarked_row_is_not_served(self, details: list, reason: str) -> None:
        """Pre-#349 malformed replies stored without a failure marker are re-assessed (#357)."""
        assert reason in (failure_placeholder_reason(details) or '')
        with self._db(details):
            assert get_cached_assessment(42, '1.0.0') is None

    def test_well_formed_rows_are_served(self) -> None:
        """Full LLM component sets and study-assessment rows stay cached."""
        study_assessment_mq = [
            ('methodological_quality', name, 'yes', 2.0, None,
             f'{verb} from StudyAssessmentAgent: ...')
            for name, verb in (('randomization', 'Extracted'), ('blinding', 'Extracted'),
                               ('other_components', 'Estimated'))
        ]
        details = [
            self.REAL_DETAIL,
            *study_assessment_mq,
            *_components('risk_of_bias', ROB_COMPONENTS),
        ]
        with self._db(details):
            assert get_cached_assessment(42, '1.0.0') is not None

    def test_current_writers_rows_are_served(self) -> None:
        """What today's assessors store is never mistaken for a placeholder."""
        reply = {'score': 1.0, 'evidence': 'e', 'reasoning': 'r'}
        dimensions = [
            extract_study_type({'title': 'A randomized controlled trial', 'abstract': ''}),
            extract_study_type({'title': 'Nothing to see', 'abstract': ''}),
            calculate_methodological_quality_score({n: dict(reply) for n in MQ_COMPONENTS}),
            calculate_risk_of_bias_score({n: dict(reply) for n in ROB_COMPONENTS}),
        ]
        from_study_assessment = [
            extract_mq_from_study_assessment({'is_randomized': True, 'quality_score': 7}),
            extract_rob_from_study_assessment({'selection_bias_risk': 'low'}),
        ]
        for rows in (dimensions, from_study_assessment):
            details = [
                (d.dimension, d.component, d.extracted_value, d.score_contribution,
                 d.evidence_text, d.reasoning)
                for dim in rows for d in dim.details
            ]
            assert failure_placeholder_reason(details) is None, details

    def test_configured_study_type_is_served(self) -> None:
        """A study type of the configured hierarchy is not off-hierarchy."""
        details = [*self.MQ_DETAILS,
                   ('study_design', 'study_type', 'n_of_1', 9.0, None, 'LLM extraction')]
        with self._db(details):
            assert get_cached_assessment(42, '1.0.0') is None
        with self._db(details):
            assert get_cached_assessment(42, '1.0.0', study_types={'n_of_1': 9.0}) is not None

    def test_agent_version_is_the_class_version(
        self, monkeypatch: pytest.MonkeyPatch
    ) -> None:
        """Cache keys use VERSION, which QualityAssessor's cache key reads too."""
        from bmlibrarian.agents.systematic_review.quality import QualityAssessor

        # A value no fallback or config default produces
        monkeypatch.setattr(PaperWeightAssessmentAgent, 'VERSION', '9.9.9')
        monkeypatch.setattr(QualityAssessor, '_agent_version_cache', {})

        assert PaperWeightAssessmentAgent(show_model_info=False).version == '9.9.9'
        assert QualityAssessor()._get_agent_version('paper_weight') == '9.9.9'

    def test_store_replaces_old_details(self, sample_result: PaperWeightResult) -> None:
        """Re-storing deletes the old detail rows first, so a placeholder can't survive."""
        with self._db([]) as get_manager:
            cur = (get_manager.return_value.get_connection.return_value
                   .__enter__.return_value.cursor.return_value.__enter__.return_value)
            store_assessment(sample_result)

        statements = [c.args[0] for c in cur.execute.call_args_list]
        delete_at = next(i for i, sql in enumerate(statements)
                         if 'DELETE FROM paper_weights.assessment_details' in sql)
        first_insert = next(i for i, sql in enumerate(statements)
                            if 'INSERT INTO paper_weights.assessment_details' in sql)
        assert delete_at < first_insert
        # the id the upsert returned (first column of the fetched row)
        assert cur.execute.call_args_list[delete_at].args[1] == (self.ASSESSMENT_ROW[0],)
